//! ProviderIcon assets from Paseo's components/icons and ACP provider catalog.
//! Key by public provider ID, never by arbitrary ACP asset names.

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_icons_validate_and_decode() {
        let state = crate::state::State::default();
        state.plugin_icons.begin_frame(1.);
        assert_eq!(BUILTINS.len(), 10);
        assert_eq!(CATALOG.len(), 39);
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
}
