//! Upstream-aligned built-in, opt-in bundled, and derived provider registry.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use paseo_protocol::{AgentMode, AgentModelDefinition, AgentOptionControl, AgentSelectOption};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::locator::{executable_candidates, executable_file, lookup_env};

/// Execution backend kind for a registered provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Claude,
    Codex,
    Copilot,
    OpenCode,
    Pi,
    Omp,
    Antigravity,
    Muse,
    GenericAcp,
    /// Contributed by a plugin, whose host process runs it.
    Plugin,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Copilot => "copilot",
            Self::OpenCode => "opencode",
            Self::Pi => "pi",
            Self::Omp => "omp",
            Self::Antigravity => "antigravity",
            Self::Muse => "muse",
            Self::GenericAcp => "acp",
            Self::Plugin => "plugin",
        }
    }

    pub fn from_builtin_id(id: &str) -> Option<Self> {
        match id {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "copilot" => Some(Self::Copilot),
            "opencode" => Some(Self::OpenCode),
            "pi" => Some(Self::Pi),
            "omp" => Some(Self::Omp),
            "antigravity" => Some(Self::Antigravity),
            "muse" => Some(Self::Muse),
            _ => None,
        }
    }
}

/// Static mode metadata matching upstream `AgentProviderModeDefinition`.
#[derive(Clone, Copy, Debug)]
pub struct BuiltinModeDef {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub icon: &'static str,
    pub color_tier: &'static str,
    pub is_unattended: bool,
}

impl BuiltinModeDef {
    pub fn to_agent_mode(self) -> AgentMode {
        AgentMode {
            id: self.id.to_owned(),
            label: self.label.to_owned(),
            description: Some(self.description.to_owned()),
            icon: Some(self.icon.to_owned()),
            color_tier: Some(self.color_tier.to_owned()),
            is_unattended: self.is_unattended.then_some(true),
        }
    }
}

/// Static definition of a built-in or opt-in bundled provider.
#[derive(Clone, Copy, Debug)]
pub struct BuiltinProviderDef {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub docs_url: &'static str,
    pub install_url: &'static str,
    pub default_command: &'static [&'static str],
    pub enabled_by_default: bool,
    pub requires_configuration: bool,
    pub kind: ProviderKind,
    pub default_mode_id: Option<&'static str>,
    pub modes: &'static [BuiltinModeDef],
    pub launch_wrap: bool,
}

pub const CLAUDE_MODES: &[BuiltinModeDef] = &[
    BuiltinModeDef {
        id: "plan",
        label: "Plan Mode",
        description: "Analyze the codebase without executing tools or edits",
        icon: "ShieldEllipsis",
        color_tier: "planning",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: "default",
        label: "Always Ask",
        description: "Prompts for permission the first time a tool is used",
        icon: "Shield",
        color_tier: "safe",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: "acceptEdits",
        label: "Accept File Edits",
        description: "Automatically approves edit-focused tools without prompting",
        icon: "ShieldPlus",
        color_tier: "moderate",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: "auto",
        label: "Auto mode",
        description: "Uses a model classifier to review permission prompts automatically",
        icon: "ShieldCheck",
        color_tier: "moderate",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: "bypassPermissions",
        label: "Bypass",
        description: "Skip all permission prompts (use with caution)",
        icon: "ShieldOff",
        color_tier: "dangerous",
        is_unattended: true,
    },
];

pub const CODEX_MODES: &[BuiltinModeDef] = &[
    BuiltinModeDef {
        id: "auto",
        label: "Default Permissions",
        description: "Edit files and run commands with Codex's default approval flow.",
        icon: "Shield",
        color_tier: "moderate",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: "auto-review",
        label: "Auto-review",
        description: "Same workspace-write permissions as Default, but eligible `on-request` approvals are routed through the auto-reviewer subagent.",
        icon: "ShieldCheck",
        color_tier: "moderate",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: "full-access",
        label: "Full Access",
        description: "Edit files, run commands, and access the network without additional prompts.",
        icon: "ShieldOff",
        color_tier: "dangerous",
        is_unattended: true,
    },
];

pub const COPILOT_AGENT_MODE_ID: &str =
    "https://agentclientprotocol.com/protocol/session-modes#agent";
pub const COPILOT_PLAN_MODE_ID: &str =
    "https://agentclientprotocol.com/protocol/session-modes#plan";
pub const COPILOT_AUTOPILOT_MODE_ID: &str =
    "https://agentclientprotocol.com/protocol/session-modes#autopilot";
pub const COPILOT_ALLOW_ALL_MODE_ID: &str = "allow-all";

pub const COPILOT_MODES: &[BuiltinModeDef] = &[
    BuiltinModeDef {
        id: COPILOT_AGENT_MODE_ID,
        label: "Agent",
        description: "Default agent mode for conversational interactions",
        icon: "Shield",
        color_tier: "moderate",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: COPILOT_PLAN_MODE_ID,
        label: "Plan",
        description: "Plan mode for creating and executing multi-step plans",
        icon: "ShieldEllipsis",
        color_tier: "planning",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: COPILOT_ALLOW_ALL_MODE_ID,
        label: "Allow All",
        description: "Automatically approves all Copilot tool, path, and URL requests.",
        icon: "ShieldOff",
        color_tier: "dangerous",
        is_unattended: true,
    },
];

pub const OPENCODE_MODES: &[BuiltinModeDef] = &[
    BuiltinModeDef {
        id: "build",
        label: "Build",
        description: "Allows edits and tool execution for implementation work",
        icon: "Shield",
        color_tier: "moderate",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: "plan",
        label: "Plan",
        description: "Read-only planning mode that avoids file edits",
        icon: "ShieldEllipsis",
        color_tier: "planning",
        is_unattended: false,
    },
];

pub const OMP_MODES: &[BuiltinModeDef] = &[
    BuiltinModeDef {
        id: "full",
        label: "Full Access",
        description: "Launches OMP with yolo approval mode so tools run without prompts.",
        icon: "ShieldOff",
        color_tier: "dangerous",
        is_unattended: true,
    },
    BuiltinModeDef {
        id: "write",
        label: "Write Approval",
        description: "Launches OMP with write approval mode — reads are free, writes require approval.",
        icon: "ShieldAlert",
        color_tier: "moderate",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: "ask",
        label: "Always Ask",
        description: "Launches OMP with always-ask approval mode for write and exec tools.",
        icon: "ShieldCheck",
        color_tier: "safe",
        is_unattended: false,
    },
];

pub const ANTIGRAVITY_MODES: &[BuiltinModeDef] = &[
    BuiltinModeDef {
        id: "default",
        label: "Default",
        description: "Ask before editing files or running commands.",
        icon: "Shield",
        color_tier: "safe",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: "plan",
        label: "Plan",
        description: "Plan before editing files or running commands.",
        icon: "ShieldEllipsis",
        color_tier: "safe",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: "accept-edits",
        label: "Accept edits",
        description: "Approve edits automatically.",
        icon: "ShieldPlus",
        color_tier: "moderate",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: "auto",
        label: "Auto",
        description: "Run tools automatically including outside the workspace.",
        icon: "ShieldAlert",
        color_tier: "dangerous",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: "full-access",
        label: "Full access",
        description: "Approve tool requests without asking.",
        icon: "ShieldOff",
        color_tier: "dangerous",
        is_unattended: true,
    },
];

pub const MUSE_MODES: &[BuiltinModeDef] = &[
    BuiltinModeDef {
        id: "onRequest",
        label: "Default",
        description: "Default Muse approval policy.",
        icon: "ShieldCheck",
        color_tier: "safe",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: "promptUnmatched",
        label: "Ask",
        description: "Ask for unmatched tool requests.",
        icon: "ShieldAlert",
        color_tier: "moderate",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: "denyUnmatched",
        label: "Strict",
        description: "Deny unmatched tool requests.",
        icon: "ShieldCheck",
        color_tier: "safe",
        is_unattended: false,
    },
    BuiltinModeDef {
        id: "allowAll",
        label: "Full access",
        description: "Approve all Muse tool requests without prompting.",
        icon: "ShieldOff",
        color_tier: "dangerous",
        is_unattended: true,
    },
];

/// Always-registered built-in and bundled default providers.
pub const DEFAULT_PROVIDER_DEFS: &[BuiltinProviderDef] = &[
    BuiltinProviderDef {
        id: "claude",
        label: "Claude",
        description: "Anthropic's multi-tool assistant with MCP support, streaming, and deep reasoning",
        docs_url: "https://paseo.sh/docs/supported-providers/claude-code",
        install_url: "https://docs.anthropic.com/en/docs/claude-code/overview",
        default_command: &["claude"],
        enabled_by_default: true,
        requires_configuration: false,
        kind: ProviderKind::Claude,
        default_mode_id: Some("auto"),
        modes: CLAUDE_MODES,
        launch_wrap: true,
    },
    BuiltinProviderDef {
        id: "codex",
        label: "Codex",
        description: "OpenAI's Codex workspace agent with sandbox controls and optional network access",
        docs_url: "https://paseo.sh/docs/supported-providers/codex",
        install_url: "https://developers.openai.com/codex/cli/",
        default_command: &["codex", "app-server"],
        enabled_by_default: true,
        requires_configuration: false,
        kind: ProviderKind::Codex,
        default_mode_id: Some("auto-review"),
        modes: CODEX_MODES,
        launch_wrap: true,
    },
    BuiltinProviderDef {
        id: "copilot",
        label: "Copilot",
        description: "GitHub Copilot via Agent Client Protocol with dynamic modes and session support",
        docs_url: "https://paseo.sh/docs/supported-providers/github-copilot",
        install_url: "https://docs.github.com/en/copilot/how-tos/copilot-cli/set-up-copilot-cli/install-copilot-cli",
        default_command: &["copilot", "--acp"],
        enabled_by_default: true,
        requires_configuration: false,
        kind: ProviderKind::Copilot,
        default_mode_id: Some(COPILOT_AGENT_MODE_ID),
        modes: COPILOT_MODES,
        launch_wrap: true,
    },
    BuiltinProviderDef {
        id: "opencode",
        label: "OpenCode",
        description: "Open-source coding assistant with multi-provider model support",
        docs_url: "https://paseo.sh/docs/supported-providers/opencode",
        install_url: "https://opencode.ai/docs/",
        default_command: &["opencode"],
        enabled_by_default: true,
        requires_configuration: false,
        kind: ProviderKind::OpenCode,
        default_mode_id: None,
        modes: OPENCODE_MODES,
        launch_wrap: true,
    },
    BuiltinProviderDef {
        id: "pi",
        label: "Pi",
        description: "Minimal terminal-based coding agent with multi-provider LLM support",
        docs_url: "https://paseo.sh/docs/supported-providers/pi",
        install_url: "https://github.com/badlogic/pi-mono",
        default_command: &["pi"],
        enabled_by_default: true,
        requires_configuration: false,
        kind: ProviderKind::Pi,
        default_mode_id: None,
        modes: &[],
        launch_wrap: true,
    },
    BuiltinProviderDef {
        id: "omp",
        label: "Oh My Pi",
        description: "Multi-provider coding agent with native approvals, host tools, and subagents",
        docs_url: "https://paseo.sh/docs/supported-providers/omp",
        install_url: "https://github.com/can1357/oh-my-pi",
        default_command: &["omp"],
        enabled_by_default: false,
        requires_configuration: false,
        kind: ProviderKind::Omp,
        default_mode_id: Some("full"),
        modes: OMP_MODES,
        launch_wrap: true,
    },
    BuiltinProviderDef {
        id: "antigravity",
        label: "Antigravity",
        description: "Antigravity CLI on your host",
        docs_url: "https://paseo.sh/docs/supported-providers/antigravity#troubleshooting",
        install_url: "https://antigravity.google/docs/getting-started?tab=cli",
        default_command: &["agy", "acp"],
        enabled_by_default: true,
        requires_configuration: false,
        kind: ProviderKind::Antigravity,
        default_mode_id: Some("full-access"),
        modes: ANTIGRAVITY_MODES,
        launch_wrap: true,
    },
    BuiltinProviderDef {
        id: "muse",
        label: "Muse Code",
        description: "Meta's terminal coding agent via Muse Session Protocol",
        docs_url: "https://paseo.sh/docs/supported-providers/muse-code",
        install_url: "https://paseo.sh/docs/muse-code",
        default_command: &["muse"],
        enabled_by_default: true,
        requires_configuration: false,
        kind: ProviderKind::Muse,
        default_mode_id: Some("onRequest"),
        modes: MUSE_MODES,
        launch_wrap: true,
    },
];

/// Opt-in bundled ACP providers (included in the registry only when configured in `config.json`).
pub const OPT_IN_BUNDLED_PROVIDER_DEFS: &[BuiltinProviderDef] = &[
    BuiltinProviderDef {
        id: "fx",
        label: "fx",
        description: "Vercel Labs' tiny, open, native coding agent",
        docs_url: "https://fx.sh/docs/getting-started/installation",
        install_url: "https://fx.sh/docs/getting-started/installation",
        default_command: &["fx", "acp"],
        enabled_by_default: true,
        requires_configuration: true,
        kind: ProviderKind::GenericAcp,
        default_mode_id: None,
        modes: &[],
        launch_wrap: true,
    },
    BuiltinProviderDef {
        id: "goose",
        label: "goose",
        description: "A local, extensible, open source AI agent that automates engineering tasks",
        docs_url: "https://block.github.io/goose/",
        install_url: "https://block.github.io/goose/",
        default_command: &["goose", "acp"],
        enabled_by_default: true,
        requires_configuration: true,
        kind: ProviderKind::GenericAcp,
        default_mode_id: None,
        modes: &[],
        launch_wrap: true,
    },
    BuiltinProviderDef {
        id: "hermes",
        label: "Hermes",
        description: "Nous Research self-improving AI agent",
        docs_url: "https://hermes-agent.nousresearch.com/docs/user-guide/features/acp",
        install_url: "https://hermes-agent.nousresearch.com/docs/user-guide/features/acp",
        default_command: &["hermes", "acp"],
        enabled_by_default: true,
        requires_configuration: true,
        kind: ProviderKind::GenericAcp,
        default_mode_id: None,
        modes: &[],
        launch_wrap: true,
    },
    BuiltinProviderDef {
        id: "hoplite",
        label: "Hoplite",
        description: "Cloud coding agent through the local hoplite acp bridge",
        docs_url: "https://hoplite.sh/docs/cli#install",
        install_url: "https://hoplite.sh/docs/cli#install",
        default_command: &["hoplite", "acp"],
        enabled_by_default: true,
        requires_configuration: true,
        kind: ProviderKind::GenericAcp,
        default_mode_id: None,
        modes: &[],
        launch_wrap: true,
    },
];

pub fn find_builtin_def(id: &str) -> Option<&'static BuiltinProviderDef> {
    DEFAULT_PROVIDER_DEFS
        .iter()
        .chain(OPT_IN_BUNDLED_PROVIDER_DEFS.iter())
        .find(|def| def.id == id)
}

pub fn find_default_provider_def(id: &str) -> Option<&'static BuiltinProviderDef> {
    DEFAULT_PROVIDER_DEFS.iter().find(|def| def.id == id)
}

pub fn find_opt_in_provider_def(id: &str) -> Option<&'static BuiltinProviderDef> {
    OPT_IN_BUNDLED_PROVIDER_DEFS.iter().find(|def| def.id == id)
}

/// Mirror of `paseo_core::config::ProviderProfileModel` so `paseo-agent` stays
/// independent of `paseo-core`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelOverride {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "isDefault", default, skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
    #[serde(
        rename = "thinkingOptions",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_options: Option<Vec<AgentSelectOption>>,
}

/// Mirror of `paseo_core::config::ProviderOverride`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderOverrideInput {
    #[serde(default)]
    pub extends: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub command: Option<Vec<String>>,
    #[serde(default)]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub options: Option<Map<String, Value>>,
    #[serde(default)]
    pub params: Option<Map<String, Value>>,
    #[serde(default)]
    pub models: Option<Vec<ProviderModelOverride>>,
    #[serde(rename = "additionalModels", default)]
    pub additional_models: Option<Vec<ProviderModelOverride>>,
    #[serde(rename = "shownModels", default)]
    pub shown_models: Option<Vec<String>>,
    #[serde(rename = "disallowedTools", default)]
    pub disallowed_tools: Option<Vec<String>>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub order: Option<f64>,
}

/// Resolved runtime specification for a single provider in the daemon registry.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedProviderConfig {
    pub id: String,
    pub label: String,
    pub description: String,
    pub docs_url: Option<String>,
    pub install_url: Option<String>,
    pub kind: ProviderKind,
    /// `"builtin"` for default providers, `"custom"` for opt-in bundled and derived/ACP providers,
    /// `"plugin"` for providers a plugin contributes.
    pub source: &'static str,
    pub derived_from: Option<String>,
    pub enabled: bool,
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub options: Map<String, Value>,
    pub models: Vec<ProviderModelOverride>,
    pub additional_models: Vec<ProviderModelOverride>,
    pub shown_models: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub default_mode_id: Option<String>,
    pub default_modes: Vec<AgentMode>,
    pub order: Option<f64>,
    pub launch_wrap: bool,
    /// Whether the OpenCode service of the user may answer for the provider. The daemon decides.
    pub opencode_service: bool,
}

impl ResolvedProviderConfig {
    pub fn program(&self) -> Option<&str> {
        self.command.first().map(String::as_str)
    }

    pub fn args(&self) -> &[String] {
        self.command.get(1..).unwrap_or(&[])
    }
}

/// Resolve the full provider registry from `agents.providers` overrides,
/// matching upstream `buildProviderRegistry`.
pub fn resolve_provider_registry(
    overrides: &BTreeMap<String, ProviderOverrideInput>,
) -> Vec<ResolvedProviderConfig> {
    let mut by_id: BTreeMap<String, ResolvedProviderConfig> = BTreeMap::new();
    let mut order_list: Vec<String> = Vec::new();

    // 1. Always-registered default providers.
    for def in DEFAULT_PROVIDER_DEFS {
        let ov = overrides.get(def.id);
        let command = ov
            .and_then(|o| o.command.clone())
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| {
                def.default_command
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect()
            });
        let env = ov.and_then(|o| o.env.clone()).unwrap_or_default();
        let options = ov
            .and_then(|o| o.options.clone().or_else(|| o.params.clone()))
            .unwrap_or_default();
        let resolved = ResolvedProviderConfig {
            id: def.id.to_owned(),
            label: ov
                .and_then(|o| o.label.clone())
                .unwrap_or_else(|| def.label.to_owned()),
            description: ov
                .and_then(|o| o.description.clone())
                .unwrap_or_else(|| def.description.to_owned()),
            docs_url: Some(def.docs_url.to_owned()),
            install_url: Some(def.install_url.to_owned()),
            kind: def.kind,
            source: "builtin",
            derived_from: None,
            enabled: ov.and_then(|o| o.enabled).unwrap_or(def.enabled_by_default),
            command,
            env,
            options,
            models: ov.and_then(|o| o.models.clone()).unwrap_or_default(),
            additional_models: ov
                .and_then(|o| o.additional_models.clone())
                .unwrap_or_default(),
            shown_models: ov.and_then(|o| o.shown_models.clone()).unwrap_or_default(),
            disallowed_tools: ov
                .and_then(|o| o.disallowed_tools.clone())
                .unwrap_or_default(),
            default_mode_id: def.default_mode_id.map(str::to_owned),
            default_modes: def.modes.iter().map(|m| m.to_agent_mode()).collect(),
            order: ov.and_then(|o| o.order),
            launch_wrap: def.launch_wrap,
            opencode_service: false,
        };
        order_list.push(def.id.to_owned());
        by_id.insert(def.id.to_owned(), resolved);
    }

    // 2. Opt-in bundled ACP providers (present only when configured in overrides).
    for def in OPT_IN_BUNDLED_PROVIDER_DEFS {
        let Some(ov) = overrides.get(def.id) else {
            continue;
        };
        let command = ov
            .command
            .clone()
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| {
                def.default_command
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect()
            });
        let resolved = ResolvedProviderConfig {
            id: def.id.to_owned(),
            label: ov.label.clone().unwrap_or_else(|| def.label.to_owned()),
            description: ov
                .description
                .clone()
                .unwrap_or_else(|| def.description.to_owned()),
            docs_url: Some(def.docs_url.to_owned()),
            install_url: Some(def.install_url.to_owned()),
            kind: def.kind,
            source: "custom",
            derived_from: None,
            enabled: ov.enabled.unwrap_or(def.enabled_by_default),
            command,
            env: ov.env.clone().unwrap_or_default(),
            options: ov
                .options
                .clone()
                .or_else(|| ov.params.clone())
                .unwrap_or_default(),
            models: ov.models.clone().unwrap_or_default(),
            additional_models: ov.additional_models.clone().unwrap_or_default(),
            shown_models: ov.shown_models.clone().unwrap_or_default(),
            disallowed_tools: ov.disallowed_tools.clone().unwrap_or_default(),
            default_mode_id: def.default_mode_id.map(str::to_owned),
            default_modes: def.modes.iter().map(|m| m.to_agent_mode()).collect(),
            order: ov.order,
            launch_wrap: def.launch_wrap,
            opencode_service: false,
        };
        order_list.push(def.id.to_owned());
        by_id.insert(def.id.to_owned(), resolved);
    }

    // 3. Custom providers (`extends: "acp"` or `extends: "<base>"`).
    for (id, ov) in overrides {
        if by_id.contains_key(id) || find_default_provider_def(id).is_some() {
            continue;
        }
        let Some(extends) = ov.extends.as_deref() else {
            continue;
        };
        if extends == "acp" {
            let Some(command) = ov.command.clone().filter(|c| !c.is_empty()) else {
                continue;
            };
            let label = ov.label.clone().unwrap_or_else(|| id.clone());
            let resolved = ResolvedProviderConfig {
                id: id.clone(),
                label,
                description: ov
                    .description
                    .clone()
                    .unwrap_or_else(|| "Custom ACP provider".to_owned()),
                docs_url: None,
                install_url: None,
                kind: ProviderKind::GenericAcp,
                source: "custom",
                derived_from: None,
                enabled: ov.enabled.unwrap_or(true),
                command,
                env: ov.env.clone().unwrap_or_default(),
                options: ov
                    .options
                    .clone()
                    .or_else(|| ov.params.clone())
                    .unwrap_or_default(),
                models: ov.models.clone().unwrap_or_default(),
                additional_models: ov.additional_models.clone().unwrap_or_default(),
                shown_models: ov.shown_models.clone().unwrap_or_default(),
                disallowed_tools: ov.disallowed_tools.clone().unwrap_or_default(),
                default_mode_id: None,
                default_modes: Vec::new(),
                order: ov.order,
                launch_wrap: true,
                opencode_service: false,
            };
            order_list.push(id.clone());
            by_id.insert(id.clone(), resolved);
            continue;
        }
        // A provider that the user configured is no base, as upstream.
        let base = by_id
            .get(extends)
            .filter(|_| find_builtin_def(extends).is_some());
        let Some(base) = base.cloned() else {
            continue;
        };
        let resolved = derive_provider(id, &base, ov);
        order_list.push(id.clone());
        by_id.insert(id.clone(), resolved);
    }

    let mut result: Vec<ResolvedProviderConfig> = order_list
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect();

    // Sort providers that specify an explicit `order` first, keeping manifest order on ties.
    result.sort_by(|a, b| match (a.order, b.order) {
        (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    result
}

/// Objects merge recursively, and any other value replaces the one of the base.
pub fn merge_provider_options(base: &mut Map<String, Value>, own: &Map<String, Value>) {
    for (key, value) in own {
        match (base.get_mut(key), value) {
            (Some(Value::Object(base)), Value::Object(own)) => merge_provider_options(base, own),
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
}

/// The provider `id` that extends `base`, with its own settings on top.
pub fn derive_provider(
    id: &str,
    base: &ResolvedProviderConfig,
    ov: &ProviderOverrideInput,
) -> ResolvedProviderConfig {
    let mut env = base.env.clone();
    if let Some(extra) = &ov.env {
        env.extend(extra.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    let mut disallowed_tools = base.disallowed_tools.clone();
    if let Some(extra) = &ov.disallowed_tools {
        disallowed_tools.extend(extra.iter().cloned());
    }
    let mut options = base.options.clone();
    if let Some(own) = ov.options.as_ref().or(ov.params.as_ref()) {
        merge_provider_options(&mut options, own);
    }
    let command = ov
        .command
        .clone()
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| base.command.clone());
    ResolvedProviderConfig {
        id: id.to_owned(),
        label: ov.label.clone().unwrap_or_else(|| id.to_owned()),
        description: ov
            .description
            .clone()
            .unwrap_or_else(|| base.description.clone()),
        docs_url: base.docs_url.clone(),
        install_url: base.install_url.clone(),
        kind: base.kind,
        source: "custom",
        derived_from: Some(base.id.clone()),
        enabled: ov.enabled.unwrap_or(true),
        command,
        env,
        options,
        models: ov.models.clone().unwrap_or_default(),
        additional_models: ov.additional_models.clone().unwrap_or_default(),
        shown_models: ov.shown_models.clone().unwrap_or_default(),
        disallowed_tools,
        default_mode_id: base.default_mode_id.clone(),
        default_modes: base.default_modes.clone(),
        order: ov.order,
        launch_wrap: base.launch_wrap,
        opencode_service: false,
    }
}

/// Apply `models` and `additional_models` overrides onto a discovered runtime model list.
pub fn merge_provider_models(
    provider_id: &str,
    profile_models: &[ProviderModelOverride],
    additional_models: &[ProviderModelOverride],
    runtime_models: Vec<AgentModelDefinition>,
) -> Vec<AgentModelDefinition> {
    let to_wire = |m: &ProviderModelOverride| {
        let default_thinking_option_id = m.thinking_options.as_deref().and_then(|opts| {
            opts.iter()
                .find(|o| o.is_default == Some(true) && !o.id.is_empty())
                .map(|o| o.id.clone())
        });
        AgentModelDefinition {
            provider: provider_id.to_owned(),
            id: m.id.clone(),
            aliases: None,
            is_selectable: None,
            label: m.label.clone(),
            description: m.description.clone(),
            is_default: m.is_default,
            metadata: None,
            context_window_max_tokens: None,
            thinking_options: m.thinking_options.clone(),
            default_thinking_option_id,
            legacy: None,
        }
    };

    let mut models: Vec<AgentModelDefinition> = if !profile_models.is_empty() {
        profile_models.iter().map(to_wire).collect()
    } else {
        runtime_models
            .into_iter()
            .map(|mut m| {
                m.provider = provider_id.to_owned();
                m
            })
            .collect()
    };

    let mut has_additional_default = false;
    for extra in additional_models {
        let mapped = to_wire(extra);
        if mapped.is_default == Some(true) {
            has_additional_default = true;
        }
        if let Some(existing) = models.iter_mut().find(|m| m.id == extra.id) {
            existing.label = mapped.label;
            if mapped.description.is_some() {
                existing.description = mapped.description;
            }
            existing.is_default = mapped.is_default.or(existing.is_default);
            if existing.is_selectable == Some(false) {
                existing.is_selectable = Some(true);
            }
            if mapped.thinking_options.is_some() {
                existing.thinking_options = mapped.thinking_options;
            }
            if mapped.default_thinking_option_id.is_some() {
                existing.default_thinking_option_id = mapped.default_thinking_option_id;
            }
        } else {
            models.push(mapped);
        }
    }

    if has_additional_default {
        for model in &mut models {
            let is_extra_default = additional_models
                .iter()
                .any(|m| m.id == model.id && m.is_default == Some(true));
            if !is_extra_default {
                model.is_default = Some(false);
            }
        }
    }

    models
}

/// Codex option controls matching upstream `codex-feature-definitions.ts`.
pub fn codex_option_controls() -> Vec<AgentOptionControl> {
    let json_val = json!([
        {
            "type": "select",
            "key": "service_tier",
            "label": "Speed",
            "description": "Choose processing speed. Faster tiers increase usage.",
            "tooltip": "Select speed",
            "icon": "zap",
            "desktopTrigger": "icon",
            "defaultValue": "default",
            "choices": [
                { "value": "default", "label": "Normal" },
                { "value": "fast", "label": "Fast" },
                { "value": "flex", "label": "Flex" }
            ]
        },
        {
            "type": "toggle",
            "key": "plan_mode",
            "label": "Plan",
            "description": "Switch Codex into planning-only collaboration mode",
            "tooltip": "Toggle plan mode",
            "icon": "list-todo"
        }
    ]);
    serde_json::from_value(json_val).unwrap_or_default()
}

/// The option that approves what a tool asks for.
pub const AUTO_ACCEPT: &str = "auto_accept";

pub fn auto_accept(options: &BTreeMap<String, Value>) -> bool {
    options.get(AUTO_ACCEPT) == Some(&Value::Bool(true))
}

/// Upstream `OPENCODE_AUTO_ACCEPT_CONTROL`.
pub fn opencode_option_controls() -> Vec<AgentOptionControl> {
    auto_accept_controls("Automatically approves OpenCode tool permission prompts.")
}

/// Upstream `ACP_AUTO_ACCEPT_CONTROL`.
pub fn acp_option_controls() -> Vec<AgentOptionControl> {
    auto_accept_controls("Automatically approves ACP permission prompts.")
}

fn auto_accept_controls(description: &str) -> Vec<AgentOptionControl> {
    let controls = json!([{
        "type": "toggle",
        "key": AUTO_ACCEPT,
        "label": "Auto Accept",
        "description": description,
        "tooltip": "Auto accept permission prompts",
        "icon": "shield-check",
    }]);
    serde_json::from_value(controls).unwrap_or_default()
}

/// Locate any CLI executable using `env`, the login shell overlay, `PATH`,
/// and standard macOS/Linux fallback install directories.
pub fn locate_executable(
    program: &Path,
    env: &BTreeMap<String, String>,
) -> Result<PathBuf, String> {
    locate_executable_with_overlay(program, env, crate::login_shell::overlay())
}

pub fn locate_executable_with_overlay(
    program: &Path,
    env: &BTreeMap<String, String>,
    overlay: Option<&HashMap<String, String>>,
) -> Result<PathBuf, String> {
    locate_on(program, env, overlay, cfg!(windows))
}

fn locate_on(
    program: &Path,
    env: &BTreeMap<String, String>,
    overlay: Option<&HashMap<String, String>>,
    windows: bool,
) -> Result<PathBuf, String> {
    let program_str = program.display().to_string();
    if program_str.is_empty() {
        return Err("Empty executable name".to_owned());
    }
    let lookup = |key: &str| lookup_env(env, overlay, key, windows);
    let pathext = lookup("PATHEXT");
    let find = |base: &Path| {
        executable_candidates(base, pathext.as_deref(), windows)
            .into_iter()
            .find(|path| executable_file(path))
    };
    let home = lookup(if windows { "USERPROFILE" } else { "HOME" })
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(std::env::home_dir);
    let expanded = match (program_str.strip_prefix("~/"), &home) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => program.to_path_buf(),
    };

    if expanded.components().count() > 1 || expanded.is_absolute() {
        return find(&expanded)
            .ok_or_else(|| format!("Executable not found: {}", expanded.display()));
    }

    let mut dirs: Vec<PathBuf> = lookup("PATH")
        .map(|paths| std::env::split_paths(&paths).collect())
        .unwrap_or_default();
    dirs.extend(home.map(|home| home.join(".local").join("bin")));
    if !windows {
        dirs.extend(
            ["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"].map(PathBuf::from),
        );
    }
    dirs.iter()
        .find_map(|dir| find(&dir.join(&expanded)))
        .ok_or_else(|| format!("Executable not found on PATH: {program_str}"))
}

/// A variable as the provider's child processes see it.
pub(crate) fn provider_env(env: &BTreeMap<String, String>, key: &str) -> Option<String> {
    lookup_env(env, crate::login_shell::overlay(), key, cfg!(windows))?
        .into_string()
        .ok()
}

/// Probe `<executable> [args...] --version` with a short timeout and return the first line.
pub async fn probe_cli_version(
    executable: &Path,
    prefix_args: &[String],
    env: &BTreeMap<String, String>,
) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new(executable);
    crate::process::configure_background_command(&mut cmd);
    cmd.args(prefix_args)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    apply_merged_env(&mut cmd, env);
    let output = tokio::time::timeout(Duration::from_secs(5), cmd.output())
        .await
        .map_err(|_| format!("Timed out probing {} --version", executable.display()))?
        .map_err(|e| format!("Failed to run {}: {e}", executable.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let text = if !stdout.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    let line = text.lines().next().unwrap_or("").trim().to_owned();
    if !output.status.success() && line.is_empty() {
        return Err(format!(
            "{} --version exited with {}",
            executable.display(),
            output.status
        ));
    }
    Ok(line)
}

/// Build the merged environment for spawning a provider child process.
pub fn apply_merged_env(cmd: &mut tokio::process::Command, env: &BTreeMap<String, String>) {
    cmd.env_remove("PASEO_PASSWORD");
    if let Some(overlay) = crate::login_shell::overlay() {
        for (k, v) in overlay {
            if k != "PASEO_PASSWORD" {
                cmd.env(k, v);
            }
        }
    }
    for (k, v) in env {
        if k != "PASEO_PASSWORD" {
            cmd.env(k, v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_lookup_finds_the_launcher_beside_a_shell_script() {
        let dir = tempfile::tempdir().unwrap();
        // npm installs both of these. Windows cannot run the one without an extension.
        for name in ["codex", "codex.CMD"] {
            std::fs::write(dir.path().join(name), "").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::Permissions::from_mode(0o755);
                std::fs::set_permissions(dir.path().join(name), mode).unwrap();
            }
        }
        let env = BTreeMap::from([
            ("Path".to_owned(), dir.path().to_string_lossy().into_owned()),
            ("PATHEXT".to_owned(), ".EXE;.CMD".to_owned()),
        ]);
        let launcher = dir.path().join("codex.CMD");
        for program in [Path::new("codex"), &dir.path().join("codex"), &launcher] {
            assert_eq!(
                locate_on(program, &env, None, true).as_ref(),
                Ok(&launcher),
                "{}",
                program.display()
            );
        }
        assert!(locate_on(Path::new("missing"), &env, None, true).is_err());
    }

    #[test]
    fn default_registry_contains_all_eight_providers_with_omp_disabled() {
        let registry = resolve_provider_registry(&BTreeMap::new());
        let ids: Vec<&str> = registry.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "claude",
                "codex",
                "copilot",
                "opencode",
                "pi",
                "omp",
                "antigravity",
                "muse"
            ]
        );
        let omp = registry.iter().find(|p| p.id == "omp").unwrap();
        assert!(!omp.enabled);
        for p in registry.iter().filter(|p| p.id != "omp") {
            assert!(p.enabled, "{} should be enabled by default", p.id);
        }
    }

    #[test]
    fn opt_in_and_derived_providers_resolve_as_custom() {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "goose".to_owned(),
            ProviderOverrideInput {
                enabled: Some(true),
                ..Default::default()
            },
        );
        overrides.insert(
            "my-acp".to_owned(),
            ProviderOverrideInput {
                extends: Some("acp".to_owned()),
                label: Some("My ACP".to_owned()),
                command: Some(vec!["my-acp-bin".to_owned(), "--acp".to_owned()]),
                ..Default::default()
            },
        );
        let options = |value: Value| value.as_object().cloned();
        overrides.insert(
            "codex".to_owned(),
            ProviderOverrideInput {
                options: options(
                    json!({"endpoint": "a", "sandbox": {"mode": "read", "net": true}}),
                ),
                ..Default::default()
            },
        );
        overrides.insert(
            "codex-fast".to_owned(),
            ProviderOverrideInput {
                extends: Some("codex".to_owned()),
                label: Some("Codex Fast".to_owned()),
                env: Some(BTreeMap::from([(
                    "OPENAI_BASE_URL".into(),
                    "http://x".into(),
                )])),
                options: options(json!({"region": "jp", "sandbox": {"mode": "write"}})),
                ..Default::default()
            },
        );
        let registry = resolve_provider_registry(&overrides);
        let goose = registry.iter().find(|p| p.id == "goose").unwrap();
        assert_eq!(goose.source, "custom");
        assert_eq!(goose.kind, ProviderKind::GenericAcp);
        assert_eq!(goose.command, vec!["goose", "acp"]);

        let acp = registry.iter().find(|p| p.id == "my-acp").unwrap();
        assert_eq!(acp.source, "custom");
        assert_eq!(acp.kind, ProviderKind::GenericAcp);

        let codex_fast = registry.iter().find(|p| p.id == "codex-fast").unwrap();
        assert_eq!(codex_fast.source, "custom");
        assert_eq!(codex_fast.kind, ProviderKind::Codex);
        assert_eq!(codex_fast.derived_from.as_deref(), Some("codex"));
        assert_eq!(codex_fast.command, vec!["codex", "app-server"]);
        assert_eq!(
            codex_fast.env.get("OPENAI_BASE_URL").map(String::as_str),
            Some("http://x")
        );
        assert_eq!(
            json!(codex_fast.options),
            json!({"endpoint": "a", "region": "jp", "sandbox": {"mode": "write", "net": true}})
        );
    }
}
