//! Daemons for desktop tests that never reach the user's GitHub or Claude logins: `gh` is a
//! path that cannot be spawned (upstream's `cli_missing`), the Claude usage backend has no
//! login and the plugin registry is an empty one in the test. The bridge asks for usage reports on every connection, so every test daemon needs
//! this.

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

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

/// Lists no plugins to every request.
fn plugin_registry() -> String {
    static ADDRESS: OnceLock<SocketAddr> = OnceLock::new();
    let address = ADDRESS.get_or_init(|| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut request = BufReader::new(&stream).lines().map_while(Result::ok);
                while request.next().is_some_and(|line| !line.is_empty()) {}
                let body = serde_json::json!({
                    "schemaVersion": 1, "registry": {"name": "Test", "url": ""},
                    "categories": [], "plugins": [], "featured": [], "generatedAt": "",
                })
                .to_string();
                let length = body.len();
                let head = "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length:";
                let _ = write!(&stream, "{head} {length}\r\n\r\n{body}");
            }
        });
        address
    });
    format!("http://{address}")
}

/// Integrations without any external account.
pub fn integrations() -> DaemonIntegrations {
    DaemonIntegrations {
        network_interfaces: std::sync::Arc::new(
            paseo_daemon::integrations::OfflineNetworkInterfaces::default(),
        ),
        tunnels: Vec::new(),
        gh_program: PathBuf::from("/nonexistent/paseo-desktop-tests/gh"),
        commit_message_generator: Arc::new(OfflineCommitMessageGenerator),
        ssh_program: PathBuf::from("/nonexistent/paseo-desktop-tests/ssh"),
        tea_program: "/nonexistent/paseo-tests/tea".into(),
        glab_program: PathBuf::from("/nonexistent/paseo-desktop-tests/glab"),
        claude_usage: Arc::new(NoClaudeLogin),
        plugin_registry: Some(plugin_registry()),
        ..DaemonIntegrations::default()
    }
}

/// Set the provider env before startup so history scans cannot fall back to the
/// process environment or ~/.claude. Keep any fake command and script settings.
pub fn integrations_for(home: &std::path::Path) -> DaemonIntegrations {
    let path = home.join("config.json");
    let mut config: serde_json::Value = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(error) => panic!("reading {}: {error}", path.display()),
    };
    // Fixtures may keep provider files directly in the temporary daemon home.
    let dir = &mut config["agents"]["providers"]["claude"]["env"]["CLAUDE_CONFIG_DIR"];
    let isolated = dir.as_str().is_some_and(|value| {
        let path = std::path::Path::new(value);
        path.starts_with(home)
            && !path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
    });
    if !isolated {
        *dir = serde_json::json!(home.join("claude"));
    }
    std::fs::create_dir_all(home).unwrap();
    std::fs::write(path, config.to_string()).unwrap();
    integrations()
}
