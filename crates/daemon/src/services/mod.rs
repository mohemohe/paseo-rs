use std::path::PathBuf;

use paseo_core::registry::{ProjectRegistry, RegistryPaths, WorkspaceRegistry};

use self::agent::AgentService;
use self::plugin::PluginService;
use self::workspace::WorkspaceService;

pub(crate) mod agent;
pub(crate) mod plugin;
pub(crate) mod workspace;

/// Project/workspace registries shared by every service in one daemon.
///
/// `FileBackedRegistry` caches the file after its first load, so each daemon must use a
/// single instance per file (clones share the cache); separate instances would serve stale
/// records and refuse to write after another service changed the file.
pub(crate) struct SharedRegistries {
    pub(crate) projects: ProjectRegistry,
    pub(crate) workspaces: WorkspaceRegistry,
}

impl SharedRegistries {
    pub(crate) fn new(paseo_home: &std::path::Path) -> Self {
        let paths = RegistryPaths::new(paseo_home);
        Self {
            projects: ProjectRegistry::new(paths.projects_file),
            workspaces: WorkspaceRegistry::new(paths.workspaces_file),
        }
    }
}

pub(crate) struct DaemonServices {
    pub(crate) workspace: WorkspaceService,
    pub(crate) agent: AgentService,
    pub(crate) plugin: PluginService,
}

impl DaemonServices {
    pub(crate) fn new(paseo_home: PathBuf) -> Self {
        let registries = SharedRegistries::new(&paseo_home);
        let workspace = WorkspaceService::new(paseo_home.clone(), &registries);
        let agent = AgentService::new(
            paseo_home.clone(),
            &registries,
            workspace.update_publisher(),
        );
        Self {
            workspace,
            agent,
            plugin: PluginService::new(paseo_home),
        }
    }

    pub(crate) async fn start_configured_plugins(&self) {
        self.plugin.start_configured_plugins().await;
    }

    pub(crate) async fn shutdown_plugins(&self) {
        self.plugin.shutdown().await;
    }
}
