//! ProviderIcon assets from Paseo's components/icons and ACP provider catalog.
//! Key by public provider ID, never by arbitrary ACP asset names.
//!
//! Agent provider logos are SVGs from Dashboard Icons
//! (https://github.com/homarr-labs/dashboard-icons), including its LobeHub Icons and
//! Simple Icons entries; providers without a matching Dashboard Icons asset keep the
//! upstream Paseo artwork. See `docs/third-party-notices.md` for the notices.

macro_rules! provider_icons {
    ($($id:literal),+ $(,)?) => {
        &[$(($id, include_str!(concat!("../assets/provider-icons/", $id, ".svg")))),+]
    };
}

const BUILTINS: &[(&str, &str)] = provider_icons![
    "antigravity",
    "claude",
    "codex",
    "copilot",
    "kiro",
    "minimax",
    "muse",
    "omp",
    "opencode",
    "pi",
];

const CATALOG: &[(&str, &str)] = provider_icons![
    "amp-acp",
    "auggie",
    "autohand",
    "cline",
    "codebuddy-code",
    "codewhale",
    "cortex-code",
    "corust-agent",
    "crow-cli",
    "cursor",
    "deepagents",
    "devin",
    "dimcode",
    "dirac",
    "factory-droid",
    "fast-agent",
    "fireworks",
    "fx",
    "gemini",
    "gjc",
    "glm-acp-agent",
    "goose",
    "grok",
    "hermes",
    "hoplite",
    "junie",
    "kilo",
    "kimi",
    "minimax-code",
    "minion-code",
    "mistral-vibe",
    "nova",
    "poolside",
    "qoder",
    "qwen-code",
    "sigit",
    "stakpak",
    "traecli",
    "vtcode",
    "agy",
];

pub(crate) fn builtin_provider_icon_svg(provider: &str) -> Option<&'static str> {
    BUILTINS
        .iter()
        .find(|(id, _)| *id == provider)
        .map(|(_, svg)| *svg)
}

pub(crate) fn provider_icon_svg(provider: &str) -> Option<&'static str> {
    builtin_provider_icon_svg(provider).or_else(|| {
        CATALOG
            .iter()
            .find(|(id, _)| *id == provider)
            .map(|(_, svg)| *svg)
    })
}

/// The public provider ID for a provider name as agent views display it, such as
/// "Claude Code" or "Gemini CLI". Unknown names stay unchanged so custom providers
/// can still resolve through a host snapshot or fall back to the generic glyph.
fn provider_alias(provider: &str) -> Option<&'static str> {
    let key = provider
        .trim()
        .to_ascii_lowercase()
        .replace([' ', '_'], "-");
    Some(match key.as_str() {
        "claude" | "claude-code" | "claude-acp" => "claude",
        "codex" | "codex-acp" | "chatgpt" | "openai" => "codex",
        "kimi" | "kimi-code" | "kimi-code-cli" => "kimi",
        "copilot" | "github-copilot" | "github-copilot-cli" => "copilot",
        "gemini" | "gemini-cli" => "gemini",
        "opencode" => "opencode",
        "pi" => "pi",
        "omp" | "oh-my-pi" => "omp",
        "antigravity" | "agy" => "antigravity",
        "muse" | "muse-code" => "muse",
        "kiro" | "kiro-cli" => "kiro",
        "minimax" => "minimax",
        "minimax-code" => "minimax-code",
        "cursor" => "cursor",
        "cline" => "cline",
        "goose" => "goose",
        "qwen" | "qwen-code" => "qwen-code",
        "mistral" | "mistral-vibe" => "mistral-vibe",
        "grok" => "grok",
        "hermes" | "hermes-agent" => "hermes",
        "amp" | "amp-acp" => "amp-acp",
        "auggie" | "auggie-cli" => "auggie",
        "autohand" | "autohand-code" => "autohand",
        "codebuddy" | "codebuddy-code" => "codebuddy-code",
        "codewhale" | "code-whale" => "codewhale",
        "cortex" | "cortex-code" => "cortex-code",
        "corust" | "corust-agent" => "corust-agent",
        "crow" | "crow-cli" => "crow-cli",
        "deepagents" => "deepagents",
        "devin" | "devin-cli" => "devin",
        "dimcode" => "dimcode",
        "dirac" => "dirac",
        "factory" | "factory-droid" | "droid" => "factory-droid",
        "fast-agent" => "fast-agent",
        "fireworks" | "fireworks-ai" | "fireworks-nexus" | "fireworks-nexus-pro" => "fireworks",
        "fx" => "fx",
        "gjc" | "gajae" | "gajae-code" => "gjc",
        "glm" | "glm-agent" | "glm-acp-agent" => "glm-acp-agent",
        "hoplite" => "hoplite",
        "junie" => "junie",
        "kilo" | "kilo-code" | "kilocode" => "kilo",
        "minion" | "minion-code" => "minion-code",
        "nova" => "nova",
        "poolside" => "poolside",
        "qoder" | "qoder-cli" => "qoder",
        "sigit" | "sigit-code" | "si-git" | "si-git-code" => "sigit",
        "stakpak" => "stakpak",
        "trae" | "trae-cli" | "traecli" => "traecli",
        "vt-code" | "vtcode" => "vtcode",
        _ => return None,
    })
}

/// The canonical provider ID used to look up an agent view's icon and key.
pub(crate) fn agent_provider_id(provider: &str) -> &str {
    if provider_icon_svg(provider).is_some() {
        return provider;
    }
    provider_alias(provider).unwrap_or(provider)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_icons_validate_and_decode() {
        let state = crate::state::State::default();
        state.plugin_icons.begin_frame(1.);
        assert_eq!(BUILTINS.len(), 10);
        assert_eq!(CATALOG.len(), 40);
        for &(provider, svg) in BUILTINS.iter().chain(CATALOG) {
            assert_eq!(provider_icon_svg(provider), Some(svg));
            assert!(paseo_plugin_ui::validate_icon_svg(svg), "{provider}");
            let image =
                state
                    .plugin_icons
                    .image(&state.compose.image_cache, svg, 24., rune::Color::WHITE);
            assert!(image.wait().is_ok(), "{provider}");
        }
        for id in ["Claude", "claude-acp", "codex-acp", "github-copilot-cli"] {
            assert_eq!(provider_icon_svg(id), None);
        }
    }

    #[test]
    fn agent_provider_ids_resolve_display_labels_and_aliases() {
        for (provider, expected) in [
            ("claude", "claude"),
            ("Claude Code", "claude"),
            ("Codex", "codex"),
            ("ChatGPT", "codex"),
            ("Kimi Code CLI", "kimi"),
            ("Gemini CLI", "gemini"),
            ("MiniMax Code", "minimax-code"),
            ("Oh My Pi", "omp"),
            ("GLM Agent", "glm-acp-agent"),
            ("custom-provider", "custom-provider"),
        ] {
            assert_eq!(agent_provider_id(provider), expected, "{provider}");
        }
        assert_eq!(
            provider_icon_svg(agent_provider_id("Claude Code")),
            provider_icon_svg("claude")
        );
        assert_eq!(
            provider_icon_svg(agent_provider_id("Kimi Code CLI")),
            provider_icon_svg("kimi")
        );
        assert_eq!(
            provider_icon_svg(agent_provider_id("custom-provider")),
            None
        );
    }
}
