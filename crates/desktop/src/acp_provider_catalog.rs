//! ACP provider catalog ported from upstream `packages/app/src/data/acp-provider-catalog.ts`
//! and `packages/app/src/hooks/use-acp-provider-catalog.ts`.

use serde_json::{Map, Value, json};

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub(crate) struct AcpProviderCatalogEntry {
    pub id: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub version: &'static str,
    pub install_link: &'static str,
    pub command: &'static [&'static str],
    pub bundled_host_feature: Option<&'static str>,
    pub env: &'static [(&'static str, &'static str)],
    pub supports_mcp_servers: Option<bool>,
}

pub(crate) const ACP_PROVIDER_CATALOG: &[AcpProviderCatalogEntry] = &[
    AcpProviderCatalogEntry {
        id: "amp-acp",
        title: "Amp",
        description: "ACP wrapper for Amp - the frontier coding agent",
        version: "0.7.0",
        install_link: "https://github.com/tao12345666333/amp-acp",
        command: &["amp-acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "auggie",
        title: "Auggie CLI",
        description: "Augment Code's powerful software agent, backed by industry-leading context engine",
        version: "0.36.0",
        install_link: "https://www.augmentcode.com/",
        command: &["npx", "-y", "@augmentcode/auggie@0.36.0", "--acp"],
        bundled_host_feature: None,
        env: &[("AUGMENT_DISABLE_AUTO_UPDATE", "1")],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "autohand",
        title: "Autohand Code",
        description: "Autohand Code - AI coding agent powered by Autohand AI",
        version: "0.2.1",
        install_link: "https://www.autohand.ai/cli/",
        command: &["npx", "-y", "@autohandai/autohand-acp@0.2.1"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "cline",
        title: "Cline",
        description: "Autonomous coding agent CLI - capable of creating/editing files, running commands, using the browser, and more",
        version: "3.0.73",
        install_link: "https://cline.bot/cli",
        command: &["npx", "-y", "cline@3.0.73", "--acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "codebuddy-code",
        title: "Codebuddy Code",
        description: "Tencent Cloud's official intelligent coding tool",
        version: "manual",
        install_link: "https://www.codebuddy.cn/cli/",
        command: &["codebuddy", "--acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "codewhale",
        title: "CodeWhale",
        description: "Terminal coding agent for DeepSeek V4 and open models",
        version: "0.8.55",
        install_link: "https://codewhale.net/",
        command: &["codewhale", "serve", "--acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "cortex-code",
        title: "Cortex Code",
        description: "Snowflake's Cortex Code coding agent",
        version: "1.0.73",
        install_link: "https://docs.snowflake.com/en/user-guide/cortex-code/cortex-code-cli",
        command: &["cortex", "acp", "serve"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "corust-agent",
        title: "Corust Agent",
        description: "Co-building with a seasoned Rust partner.",
        version: "0.5.1",
        install_link: "https://github.com/Corust-ai/corust-agent-release/releases",
        command: &["corust-agent-acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "crow-cli",
        title: "crow-cli",
        description: "Minimal ACP Native Coding Agent",
        version: "0.1.23",
        install_link: "https://crow-ai.dev/",
        command: &["crow-cli", "acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "cursor",
        title: "Cursor",
        description: "Cursor's coding agent",
        version: "2026.03.30",
        install_link: "https://docs.cursor.com/en/cli/overview",
        command: &["cursor-agent", "acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "deepagents",
        title: "DeepAgents",
        description: "Batteries-included AI coding and general purpose agent powered by LangChain.",
        version: "0.1.36",
        install_link: "https://docs.langchain.com/oss/javascript/deepagents/overview",
        command: &["npx", "-y", "deepagents-acp@0.1.36"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "devin",
        title: "Devin CLI",
        description: "Cognition's Devin for Terminal via Agent Client Protocol",
        version: "manual",
        install_link: "https://cli.devin.ai/docs",
        command: &["devin", "acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "dimcode",
        title: "DimCode",
        description: "A coding agent that puts leading models at your command.",
        version: "0.5.21",
        install_link: "https://dimcode.dev/docs/acp.html",
        command: &["npx", "-y", "dimcode@0.5.21", "acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "dirac",
        title: "Dirac",
        description: "Reduces API costs by more than 50%, produces better and faster work. Uses Hash anchored parallel edits, AST manipulation and a whole lot of neat optimizations. Fully Open Source.",
        version: "0.5.23",
        install_link: "https://dirac.run",
        command: &["npx", "-y", "dirac-cli@0.5.23", "--acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "factory-droid",
        title: "Factory Droid",
        description: "Factory Droid - AI coding agent powered by Factory AI",
        version: "1.20.0",
        install_link: "https://factory.ai/product/cli",
        command: &[
            "npx",
            "-y",
            "droid@1.20.0",
            "exec",
            "--output-format",
            "acp-daemon",
        ],
        bundled_host_feature: None,
        env: &[
            ("DROID_DISABLE_AUTO_UPDATE", "true"),
            ("FACTORY_DROID_AUTO_UPDATE_ENABLED", "false"),
        ],
        supports_mcp_servers: Some(false),
    },
    AcpProviderCatalogEntry {
        id: "fast-agent",
        title: "fast-agent",
        description: "Code and build agents with comprehensive multi-provider support",
        version: "0.10.47",
        install_link: "https://fast-agent.ai/acp/",
        command: &[
            "uvx",
            "--from",
            "fast-agent-acp==0.10.47",
            "fast-agent-acp",
            "-x",
        ],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "fx",
        title: "fx",
        description: "Vercel Labs' tiny, open, native coding agent",
        version: "manual",
        install_link: "https://fx.sh/docs/getting-started/installation",
        command: &["fx", "acp"],
        bundled_host_feature: Some("fxProvider"),
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "gemini",
        title: "Gemini CLI",
        description: "Google's official CLI for Gemini",
        version: "0.65.0",
        install_link: "https://geminicli.com",
        command: &["npx", "-y", "@google/gemini-cli@0.65.0", "--acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "gjc",
        title: "Gajae Code",
        description: "Runs on the Claude/Codex/Gemini subscription you already pay for. Plan-before-mutation workflows, evidence-gated execution, and approval prompts for shell and destructive edits.",
        version: "manual",
        install_link: "https://gajae-code.com",
        command: &["gjc", "acp"],
        bundled_host_feature: None,
        env: &[("GJC_ACP_PERMISSION_MODE", "prompt")],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "glm-acp-agent",
        title: "GLM Agent",
        description: "ACP agent powered by Zhipu AI's GLM Coding Plan models (glm-5.3, glm-5.3-flash, glm-5-turbo, glm-4.7). Supports streaming, tool calls, mid-session model switching, image input via Z.AI Coding Plan Vision MCP, and session load/fork/resume with on-disk persistence.",
        version: "1.15.0",
        install_link: "https://github.com/stefandevo/glm-acp-agent",
        command: &["npx", "-y", "glm-acp-agent@1.15.0"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "goose",
        title: "goose",
        description: "A local, extensible, open source AI agent that automates engineering tasks",
        version: "1.33.1",
        install_link: "https://block.github.io/goose/",
        command: &["goose", "acp"],
        bundled_host_feature: Some("gooseProvider"),
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "grok",
        title: "Grok",
        description: "xAI's Grok Build agentic coding CLI with plan mode and parallel subagents. Requires a SuperGrok or X Premium+ subscription.",
        version: "0.2.11",
        install_link: "https://docs.x.ai/build/overview",
        command: &["grok", "agent", "stdio"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "hermes",
        title: "Hermes",
        description: "Nous Research self-improving AI agent",
        version: "manual",
        install_link: "https://hermes-agent.nousresearch.com/docs/user-guide/features/acp",
        command: &["hermes", "acp"],
        bundled_host_feature: Some("hermesProvider"),
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "hoplite",
        title: "Hoplite",
        description: "Cloud coding agent through the local hoplite acp bridge",
        version: "manual",
        install_link: "https://hoplite.sh/docs/cli#install",
        command: &["hoplite", "acp"],
        bundled_host_feature: Some("hopliteProvider"),
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "junie",
        title: "Junie",
        description: "AI Coding Agent by JetBrains",
        version: "1468.30.0",
        install_link: "https://junie.jetbrains.com/docs/junie-cli-acp.html",
        command: &["junie", "--acp", "true"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "kilo",
        title: "Kilo",
        description: "The open source coding agent",
        version: "7.2.40",
        install_link: "https://kilo.ai/docs/code-with-ai/platforms/cli",
        command: &["kilo", "acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "kiro",
        title: "Kiro CLI",
        description: "Amazon's AI coding agent with native ACP support",
        version: "manual",
        install_link: "https://kiro.dev/docs/cli/acp/",
        command: &["kiro-cli", "acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "kimi",
        title: "Kimi Code CLI",
        description: "Moonshot AI's open-source terminal coding agent",
        version: "0.11.0",
        install_link: "https://github.com/MoonshotAI/kimi-code",
        command: &["kimi", "acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "minimax-code",
        title: "MiniMax Code",
        description: "MiniMax's coding agent for the terminal",
        version: "0.6.13",
        install_link: "https://agent.minimax.io",
        command: &["npx", "-y", "-p", "@minimax-ai/code@0.6.13", "mcode", "acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "minion-code",
        title: "Minion Code",
        description: "An enhanced AI code assistant built on the Minion framework with rich development tools",
        version: "0.1.45",
        install_link: "https://github.com/femto/minion-code",
        command: &["uvx", "--from", "minion-code==0.1.45", "minion-code", "acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "mistral-vibe",
        title: "Mistral Vibe",
        description: "Mistral's open-source coding assistant",
        version: "2.9.3",
        install_link: "https://github.com/mistralai/mistral-vibe",
        command: &["vibe-acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "nova",
        title: "Nova",
        description: "Nova by Compass AI - a fully-fledged software engineer at your command",
        version: "1.1.59",
        install_link: "https://www.compassap.ai/portfolio/nova.html",
        command: &["npx", "-y", "@compass-ai/nova@1.1.59", "acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "poolside",
        title: "Poolside",
        description: "Poolside's coding agent",
        version: "1.0.0",
        install_link: "https://docs.poolside.ai/cli/pool",
        command: &["pool", "acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "qoder",
        title: "Qoder CLI",
        description: "AI coding assistant with agentic capabilities",
        version: "1.1.78",
        install_link: "https://qoder.com",
        command: &["npx", "-y", "@qoder-ai/qodercli@1.1.78", "--acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "qwen-code",
        title: "Qwen Code",
        description: "Alibaba's Qwen coding assistant",
        version: "0.26.0",
        install_link: "https://qwenlm.github.io/qwen-code-docs/en/users/overview",
        command: &[
            "npx",
            "-y",
            "@qwen-code/qwen-code@0.26.0",
            "--acp",
            "--experimental-skills",
        ],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "sigit",
        title: "siGit Code",
        description: "Local-first coding agent. Runs entirely on your machine with optional on-device LLM inference via Onde.",
        version: "1.0.3",
        install_link: "https://github.com/getsigit/sigit",
        command: &["sigit"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "stakpak",
        title: "Stakpak",
        description: "Open-source DevOps agent in Rust with enterprise-grade security",
        version: "0.3.80",
        install_link: "https://stakpak.dev/",
        command: &["stakpak", "acp"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "traecli",
        title: "TRAE CLI",
        description: "ByteDance's official TRAE coding agent with native ACP support",
        version: "manual",
        install_link: "https://docs.trae.cn/cli_get-started-with-trae-cli",
        command: &["traecli", "acp", "serve"],
        bundled_host_feature: None,
        env: &[],
        supports_mcp_servers: None,
    },
    AcpProviderCatalogEntry {
        id: "vtcode",
        title: "VT Code",
        description: "An open-source coding agent with LLM-native code understanding and robust shell safety. Supports multiple LLM providers with automatic failover and efficient context management.",
        version: "0.96.14",
        install_link: "https://github.com/vinhnx/VTCode/blob/main/docs/guides/zed-acp.md",
        command: &["vtcode", "acp"],
        bundled_host_feature: None,
        env: &[("VT_ACP_ENABLED", "1"), ("VT_ACP_ZED_ENABLED", "1")],
        supports_mcp_servers: None,
    },
];

pub(crate) fn search_catalog(query: &str) -> Vec<&'static AcpProviderCatalogEntry> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return ACP_PROVIDER_CATALOG.iter().collect();
    }
    let mut scored: Vec<(u8, &'static AcpProviderCatalogEntry)> = ACP_PROVIDER_CATALOG
        .iter()
        .filter_map(|entry| {
            let id = entry.id.to_lowercase();
            let title = entry.title.to_lowercase();
            let desc = entry.description.to_lowercase();
            let rank = if id == q || title == q {
                0
            } else if id.starts_with(&q) || title.starts_with(&q) {
                1
            } else if id.contains(&q) || title.contains(&q) {
                2
            } else if desc.contains(&q) {
                3
            } else {
                return None;
            };
            Some((rank, entry))
        })
        .collect();
    scored.sort_by_key(|(rank, entry)| (*rank, entry.id));
    scored.into_iter().map(|(_, entry)| entry).collect()
}

pub(crate) fn build_acp_provider_config_patch(
    entry: &AcpProviderCatalogEntry,
    host_supports: impl Fn(&str) -> bool,
) -> Result<Value, String> {
    if let Some(feature) = entry.bundled_host_feature {
        if host_supports(feature) {
            return Ok(json!({
                "providers": {
                    entry.id: { "enabled": true }
                }
            }));
        }
        if feature != "gooseProvider" && feature != "hermesProvider" {
            return Err(format!("Update the host to add {}.", entry.title));
        }
    }
    let env: Map<String, Value> = entry
        .env
        .iter()
        .map(|(k, v)| ((*k).to_owned(), Value::String((*v).to_owned())))
        .collect();
    let mut obj = Map::new();
    obj.insert("extends".to_owned(), Value::String("acp".to_owned()));
    obj.insert("label".to_owned(), Value::String(entry.title.to_owned()));
    obj.insert(
        "description".to_owned(),
        Value::String(entry.description.to_owned()),
    );
    obj.insert(
        "command".to_owned(),
        Value::Array(
            entry
                .command
                .iter()
                .map(|s| Value::String((*s).to_owned()))
                .collect(),
        ),
    );
    obj.insert("env".to_owned(), Value::Object(env));
    if let Some(supports_mcp) = entry.supports_mcp_servers {
        obj.insert(
            "params".to_owned(),
            json!({ "supportsMcpServers": supports_mcp }),
        );
    }
    Ok(json!({
        "providers": {
            entry.id: Value::Object(obj)
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_39_entries_and_search_ranks_matches() {
        assert_eq!(ACP_PROVIDER_CATALOG.len(), 39);
        let results = search_catalog("gemini");
        assert_eq!(results[0].id, "gemini");
        assert!(!search_catalog("rust").is_empty());
        assert_eq!(search_catalog("").len(), 39);
    }

    #[test]
    fn bundled_patch_respects_host_feature_flags() {
        let fx = ACP_PROVIDER_CATALOG.iter().find(|e| e.id == "fx").unwrap();
        assert_eq!(
            build_acp_provider_config_patch(fx, |f| f == "fxProvider").unwrap(),
            json!({"providers": {"fx": {"enabled": true}}})
        );
        assert!(build_acp_provider_config_patch(fx, |_| false).is_err());

        let goose = ACP_PROVIDER_CATALOG
            .iter()
            .find(|e| e.id == "goose")
            .unwrap();
        let fallback = build_acp_provider_config_patch(goose, |_| false).unwrap();
        assert_eq!(fallback["providers"]["goose"]["extends"], "acp");
    }
}
