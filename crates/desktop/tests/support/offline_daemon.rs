//! Offline services for desktop bridge tests.
use std::{path::Path, sync::Arc};

use paseo_desktop::daemon_host::DaemonLauncher;
use paseo_desktop_app::InProcessDaemonLauncher;

#[path = "offline_integrations.rs"]
mod offline_integrations;
pub use offline_integrations::{integrations, integrations_for};

/// Launches a daemon without external accounts.
pub fn launcher() -> Arc<dyn DaemonLauncher> {
    Arc::new(InProcessDaemonLauncher::new(integrations()))
}

/// Isolates provider files in the test home before launch.
#[allow(dead_code)]
pub fn launcher_for(home: &Path) -> Arc<dyn DaemonLauncher> {
    Arc::new(InProcessDaemonLauncher::new(integrations_for(home)))
}
