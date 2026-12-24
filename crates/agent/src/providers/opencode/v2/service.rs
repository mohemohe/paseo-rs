//! The background service that OpenCode 2 may run already for the user, and the plugin that lets
//! it use the tools of a Paseo agent (upstream `service-selection.ts` and
//! `bridge-provisioning.ts`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use super::super::super::common::{is_paseo_mcp, new_id};
use super::super::super::extension_file::ExtensionFile;
use super::super::super::session::ProviderLaunchSpec;
use super::super::{HttpTarget, OpenCodeApiVersion, SERVER_URL_ENV, Server, server_env};
use super::Api;
use crate::login_shell;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const SERVER_JS: &str = include_str!("plugin/server.js");
const STATE_JS: &str = include_str!("plugin/state.mjs");
/// How [`SERVER_JS`] starts. Upstream installs its own build under the same name.
const OWN_MARK: &str = "// paseo-rs bridge";
/// The name of the package in the user's configuration.
const MANAGED: &str = "paseo-managed-bridge";
/// Configuration that OpenCode takes on top of the files.
const CONFIG_ENV: &str = "OPENCODE_CONFIG_CONTENT";

/// What the environment of a provider may have when an OpenCode that runs already takes its
/// sessions. Anything else is meant for the process of OpenCode, so Paseo has to start it.
const SERVICE_ENV: [&str; 7] = [
    "PASEO_OPENCODE_SERVER_URL",
    "PASEO_OPENCODE_SERVER_PASSWORD",
    "PASEO_OPENCODE_BRIDGE_URL",
    "PASEO_OPENCODE_BRIDGE_PORT",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "OPENCODE_CONFIG_DIR",
];

/// Whether the sessions of a provider with this environment can go to the service of the user.
pub fn opencode_service_fits(provider_env: &BTreeMap<String, String>) -> bool {
    let mut keys = provider_env.keys();
    keys.all(|key| SERVICE_ENV.contains(&key.as_str()))
}

fn variable(env: &BTreeMap<String, String>, key: &str) -> Option<PathBuf> {
    let own = env.get(key).map(PathBuf::from);
    own.or_else(|| login_shell::var(key).map(PathBuf::from))
        .filter(|value| !value.as_os_str().is_empty())
}

fn home(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    variable(env, "HOME").or_else(std::env::home_dir)
}

/// The directory of the user's global OpenCode configuration.
fn config_directory(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    variable(env, "OPENCODE_CONFIG_DIR").or_else(|| {
        let config = variable(env, "XDG_CONFIG_HOME");
        Some(
            config
                .or_else(|| Some(home(env)?.join(".config")))?
                .join("opencode"),
        )
    })
}

fn plugin_directory(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    Some(config_directory(env)?.join("plugins/paseo-managed-bridge"))
}

/// The running service, ready to take the session, or `None` to start a server for it.
pub(in super::super::super) async fn discover(spec: &ProviderLaunchSpec) -> Option<Server> {
    if !spec.opencode_service || !spec.launch_wrap.is_empty() {
        return None;
    }
    // Before 2.0.29 a plugin could not ask for permission, which MCP tools need.
    let own_servers = spec.mcp_servers.values().all(is_paseo_mcp);
    let oldest = if own_servers { [2, 0, 10] } else { [2, 0, 29] };
    connect(&spec.env, &spec.cwd, oldest).await
}

/// The running service with the plugin in it, when it is `oldest` or newer.
pub(in super::super) async fn connect(
    env: &BTreeMap<String, String>,
    cwd: &Path,
    oldest: [u32; 3],
) -> Option<Server> {
    if server_env(env, SERVER_URL_ENV).is_some() {
        return None;
    }
    let state = variable(env, "XDG_STATE_HOME");
    let state = state.or_else(|| Some(home(env)?.join(".local/state")))?;
    let registered = tokio::fs::read(state.join("opencode/service.json")).await;
    let registered: Value = serde_json::from_slice(&registered.ok()?).ok()?;
    let url = registered["url"].as_str()?.trim_end_matches('/');
    let target = HttpTarget::from_url(url, registered["password"].as_str()).ok()?;
    if !target.is_local() {
        return None;
    }
    // The file outlives a service that crashed, and something else may listen there by now.
    let info = target.request_json("GET", "/api/info", None, PROBE_TIMEOUT);
    let info = info.await.ok()?;
    let version = &info["version"];
    if info["pid"] != registered["pid"]
        || (registered["version"].is_string() && *version != registered["version"])
    {
        return None;
    }
    let version = super::super::version_numbers(version.as_str()?)?;
    if version < oldest || version[0] != 2 {
        return None;
    }
    if let Err(error) = install_plugin(&target, env, cwd).await {
        eprintln!("The running OpenCode service cannot take the session: {error}");
        return None;
    }
    Some(Server {
        target,
        version: OpenCodeApiVersion::V2,
        child: None,
        service: true,
        plugin: None,
    })
}

async fn install_plugin(
    target: &HttpTarget,
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<(), String> {
    let config = config_directory(env).ok_or("No home directory")?;
    let api = Api::new(target.clone(), cwd);
    let entries = api.get(&format!("/config?{}", api.location)).await?;
    let mut entries = entries.as_array().into_iter().flatten();
    let same = |path: &str| {
        let resolved = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
        resolved(Path::new(path)) == resolved(&config)
    };
    if !entries
        .any(|entry| entry["type"] == "directory" && entry["path"].as_str().is_some_and(same))
    {
        return Err(format!("it does not use {}", config.display()));
    }
    let directory = plugin_directory(env).ok_or("No home directory")?;
    provision(&directory).await.map_err(|e| e.to_string())
}

/// How an OpenCode that Paseo starts for an agent gets the plugin.
pub(in super::super) enum Plugin {
    /// The user's configuration has it.
    Installed,
    /// The configuration of this one server names it.
    Given {
        _package: ExtensionFile,
        config: String,
    },
}

impl Plugin {
    pub(in super::super) async fn prepare(env: &BTreeMap<String, String>) -> Result<Self, String> {
        let directory = plugin_directory(env).ok_or("No home directory")?;
        if is_installed(&directory).await {
            let server = directory.join("server.js");
            let installed = tokio::fs::read_to_string(&server).await;
            if installed.is_ok_and(|text| text.starts_with(OWN_MARK)) {
                let updated = provision(&directory).await;
                updated.map_err(|error| error.to_string())?;
            }
            return Ok(Self::Installed);
        }
        let config = variable(env, CONFIG_ENV);
        let config = config.map(|config| config.to_string_lossy().into_owned());
        let mut config: Value = match &config {
            Some(config) => serde_json::from_str(config)
                .map_err(|error| format!("{CONFIG_ENV} is not JSON: {error}"))?,
            None => json!({}),
        };
        let package = ExtensionFile::create(
            "package.json",
            &manifest("paseo-opencode-bridge").to_string(),
        )?;
        package.add("state.mjs", STATE_JS)?;
        package.add("server.js", SERVER_JS)?;
        let url = crate::provider_image::file_url(package.directory());
        let url = url.ok_or("The temporary directory is not UTF-8")?;
        let own = json!({"package": url, "options": {}});
        let fields = config
            .as_object_mut()
            .ok_or(format!("{CONFIG_ENV} is no object"))?;
        fields
            .entry("plugins")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or("OpenCode v2 plugins must be an array")?
            .push(own);
        Ok(Self::Given {
            _package: package,
            config: config.to_string(),
        })
    }

    /// What the server needs in its environment.
    pub(in super::super) fn env(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::Installed => None,
            Self::Given { config, .. } => Some((CONFIG_ENV, config)),
        }
    }
}

/// Whether the user's OpenCode loads the plugin. It then keeps away every tool named like Paseo's
/// that did not come through the plugin.
async fn is_installed(directory: &Path) -> bool {
    let manifest = tokio::fs::read(directory.join("package.json")).await;
    let server = tokio::fs::metadata(directory.join("server.js")).await;
    manifest.is_ok_and(|manifest| is_managed(&manifest)) && server.is_ok_and(|file| file.len() > 0)
}

fn manifest(name: &str) -> Value {
    json!({
        "name": name,
        "private": true,
        "type": "module",
        "exports": {"./server": "./server.js"},
    })
}

fn is_managed(content: &[u8]) -> bool {
    let found: Value = serde_json::from_slice(content).unwrap_or_default();
    manifest(MANAGED)
        .as_object()
        .into_iter()
        .flatten()
        .all(|(key, value)| found[key] == *value)
}

/// Puts the plugin where OpenCode finds it, unless a current one is there.
async fn provision(directory: &Path) -> std::io::Result<()> {
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = ONE_AT_A_TIME.lock().await;
    let package = directory.join("package.json");
    if tokio::fs::try_exists(directory).await? {
        let content = tokio::fs::read(&package).await.unwrap_or_default();
        if !is_managed(&content) {
            return Err(std::io::Error::other(format!(
                "{} is not managed by Paseo",
                directory.display()
            )));
        }
    } else {
        tokio::fs::create_dir_all(directory).await?;
        write(&package, &manifest(MANAGED).to_string()).await?;
    }
    // OpenCode keeps this module across reloads of the plugin, so it must not change.
    let state = directory.join("state.mjs");
    if !tokio::fs::try_exists(&state).await? {
        write(&state, STATE_JS).await?;
    }
    let server = directory.join("server.js");
    let installed = tokio::fs::read_to_string(&server).await.unwrap_or_default();
    // Upstream's plugin speaks the same protocol. Replacing each other would reload it every time.
    let upstream = !installed.starts_with(OWN_MARK) && installed.contains("mcpInstructions");
    if installed != SERVER_JS && !upstream {
        write(&server, SERVER_JS).await?;
    }
    Ok(())
}

/// OpenCode watches the directory, so it must never see half a file.
async fn write(path: &Path, content: &str) -> std::io::Result<()> {
    let draft = path.with_extension(format!("{}.tmp", new_id()));
    tokio::fs::write(&draft, content).await?;
    let renamed = tokio::fs::rename(&draft, path).await;
    if renamed.is_err() {
        let _ = tokio::fs::remove_file(&draft).await;
    }
    renamed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_plugin_replaces_only_an_old_one_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().join("plugins/paseo-managed-bridge");
        let server = directory.join("server.js");
        let read = || std::fs::read_to_string(&server).unwrap();
        assert!(SERVER_JS.starts_with(OWN_MARK));
        provision(&directory).await.unwrap();
        assert_eq!(read(), SERVER_JS);
        assert_eq!(
            std::fs::read_to_string(directory.join("state.mjs")).unwrap(),
            STATE_JS
        );
        for (installed, kept) in [
            ("// paseo-rs bridge, mcpInstructions", false),
            ("var upstream = \"mcpInstructions\"", true),
            ("var old = 1", false),
        ] {
            std::fs::write(&server, installed).unwrap();
            provision(&directory).await.unwrap();
            assert_eq!(read() == installed, kept, "{installed}");
        }
        std::fs::write(directory.join("package.json"), "{\"name\":\"mine\"}").unwrap();
        std::fs::write(&server, "mine").unwrap();
        assert!(provision(&directory).await.is_err());
        assert_eq!(read(), "mine");
    }

    #[test]
    fn a_configured_process_does_not_go_to_the_service() {
        let env = |keys: &[&str]| -> BTreeMap<String, String> {
            let keys = keys.iter();
            keys.map(|key| ((*key).to_owned(), "x".to_owned()))
                .collect()
        };
        assert!(opencode_service_fits(&env(&[])));
        assert!(opencode_service_fits(&env(&["XDG_STATE_HOME"])));
        assert!(!opencode_service_fits(&env(&["OPENAI_API_KEY"])));
    }
}
