//! Daemons for desktop tests that never reach the user's GitHub or Claude logins: `gh` is a
//! path that cannot be spawned (upstream's `cli_missing`) and the Claude usage backend has no
//! login. The bridge asks for usage reports on every connection, so every test daemon needs
//! this.

use std::path::PathBuf;
use std::sync::Arc;

use paseo_daemon::integrations::OfflineCommitMessageGenerator;
use paseo_daemon::{ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonIntegrations};

struct NoClaudeLogin;

impl ClaudeUsageBackend for NoClaudeLogin {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        None
    }

    fn fetch(&self, _path: &str, _access_token: &str) -> Result<ClaudeHttpResponse, String> {
        Err("desktop tests never call the Claude API".to_owned())
    }
}

/// Integrations without any external account.
pub fn integrations() -> DaemonIntegrations {
    DaemonIntegrations {
        network_interfaces: std::sync::Arc::new(paseo_daemon::integrations::OfflineNetworkInterfaces::default()),
        tunnels: Vec::new(),
        gh_program: PathBuf::from("/nonexistent/paseo-desktop-tests/gh"),
        commit_message_generator: Arc::new(OfflineCommitMessageGenerator),
        ssh_program: PathBuf::from("/nonexistent/paseo-desktop-tests/ssh"),
        glab_program: PathBuf::from("/nonexistent/paseo-desktop-tests/glab"),
        claude_usage: Arc::new(NoClaudeLogin),
        ..DaemonIntegrations::default()
    }
}
