//! Multi-provider runtime adapters matching upstream Paseo's built-in and
//! bundled provider suite.

pub mod acp;
pub mod codex;
pub mod common;
mod extension_file;
mod extension_ui;
pub mod import;
mod live_turn;
pub mod manifest;
mod mcp_client;
pub mod muse;
pub mod omp;
pub mod opencode;
pub mod pi;
pub mod plugin;
pub mod session;
pub mod stdio_rpc;
mod stream;
mod turn_metrics;

pub use acp::{AcpAgentSession, AcpFlavor, discover_acp_catalog};
pub use codex::{
    CodexAgentSession, discover_codex_catalog, list_codex_commands, refresh_codex_prompts,
};
pub use import::{
    ImportListOptions, ImportableSession, ImportedSession, archive_native_session,
    list_importable_sessions, read_importable_session, session_import_needs_cli,
    shared_session_store, supports_session_import,
};
pub use manifest::{
    ANTIGRAVITY_MODES, AUTO_ACCEPT, BuiltinModeDef, BuiltinProviderDef, CLAUDE_MODES, CODEX_MODES,
    COPILOT_AGENT_MODE_ID, COPILOT_ALLOW_ALL_MODE_ID, COPILOT_AUTOPILOT_MODE_ID, COPILOT_MODES,
    COPILOT_PLAN_MODE_ID, DEFAULT_PROVIDER_DEFS, MUSE_MODES, OMP_MODES, OPENCODE_MODES,
    OPT_IN_BUNDLED_PROVIDER_DEFS, ProviderKind, ProviderModelOverride, ProviderOverrideInput,
    ResolvedProviderConfig, acp_option_controls, apply_merged_env, auto_accept,
    codex_option_controls, find_builtin_def, find_default_provider_def, find_opt_in_provider_def,
    locate_executable, locate_executable_with_overlay, merge_provider_models,
    opencode_option_controls, probe_cli_version, resolve_provider_registry,
};
pub use muse::{MuseAgentSession, discover_muse_catalog};
pub use omp::{OmpAgentSession, discover_omp_catalog};
pub use opencode::v2::OpenCodeV2Session;
pub use opencode::v2::service::opencode_service_fits;
pub use opencode::{
    OpenCodeAgentSession, discover_opencode_catalog, list_opencode_commands, read_legacy_mode,
};
pub use pi::{PiAgentSession, discover_pi_catalog, pi_agent_dir};
pub use plugin::{
    PLUGIN_CAPABILITIES, PLUGIN_PROTOCOL_VERSION, PluginAgentSession, PluginConnection,
    PluginInput, archive_plugin_session, bare_session_id, list_plugin_commands,
    list_plugin_sessions, read_plugin_session,
};
pub use session::{
    ObservedAccountUsage, ObservedAccountWindow, ProviderCatalogData, ProviderLaunchSpec,
    ProviderSession, StoredPrompt, is_launch_wrap_unsupported, launch_wrap_unsupported,
    list_session_commands,
};

/// Whether the models and modes of a provider depend on the directory they are listed in. The
/// others list what the host has (upstream `getCatalogCacheKey`).
pub fn lists_models_by_workspace(kind: ProviderKind) -> bool {
    matches!(
        kind,
        ProviderKind::OpenCode | ProviderKind::Pi | ProviderKind::Omp
    )
}

/// Whether the models are only listed when they are unknown or someone asks for them, because that
/// starts an agent (upstream `catalogRefresh: "on_demand"`).
pub fn lists_models_on_demand(kind: ProviderKind) -> bool {
    matches!(
        kind,
        ProviderKind::Copilot | ProviderKind::Antigravity | ProviderKind::GenericAcp
    )
}

/// Where a catalogue is listed: the workspace, or a directory without settings of its own.
fn catalog_directory(cwd: Option<&std::path::Path>) -> std::path::PathBuf {
    cwd.filter(|cwd| cwd.is_dir())
        .map_or_else(std::env::temp_dir, std::path::Path::to_path_buf)
}

/// Discover models and modes for any non-Claude provider.
pub async fn discover_provider_catalog(
    provider: &ResolvedProviderConfig,
    cwd: Option<&std::path::Path>,
) -> Result<ProviderCatalogData, String> {
    match provider.kind {
        ProviderKind::Claude => Err("Use Claude catalog discovery for Claude".to_owned()),
        ProviderKind::Plugin => Err("The plugin lists its provider's models".to_owned()),
        ProviderKind::Codex => {
            discover_codex_catalog(&provider.id, &provider.command, &provider.env).await
        }
        ProviderKind::Copilot => {
            discover_acp_catalog(
                &provider.id,
                &provider.command,
                &provider.env,
                AcpFlavor::Copilot,
                cwd,
            )
            .await
        }
        ProviderKind::Antigravity => {
            discover_acp_catalog(
                &provider.id,
                &provider.command,
                &provider.env,
                AcpFlavor::Antigravity,
                cwd,
            )
            .await
        }
        ProviderKind::GenericAcp => {
            discover_acp_catalog(
                &provider.id,
                &provider.command,
                &provider.env,
                AcpFlavor::Generic,
                cwd,
            )
            .await
        }
        ProviderKind::OpenCode => {
            discover_opencode_catalog(&provider.id, &provider.command, &provider.env, cwd).await
        }
        ProviderKind::Pi => {
            discover_pi_catalog(&provider.id, &provider.command, &provider.env, cwd).await
        }
        ProviderKind::Omp => {
            discover_omp_catalog(&provider.id, &provider.command, &provider.env, cwd).await
        }
        ProviderKind::Muse => {
            discover_muse_catalog(&provider.id, &provider.command, &provider.env).await
        }
    }
}
