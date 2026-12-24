use std::{fmt, fs, io, path::Path};

use serde_json::{Value, json};

use super::default_persisted_config;
use super::store::{normalize_path_config, parse_config_json};
use crate::private_files::write_private_file_atomic;

#[derive(Debug)]
pub struct ConfigPathError {
    pub code: &'static str,
    pub message: String,
}

impl ConfigPathError {
    fn new(message: impl ToString) -> Self {
        // Upstream throws ordinary Errors for local config operations.
        Self {
            code: "UNKNOWN_ERROR",
            message: message.to_string(),
        }
    }
}

impl fmt::Display for ConfigPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConfigPathError {}

// Serde has no runtime schema like Zod. List the model's fixed object fields
// (including union variants) so reads and deletes also reject unknown keys.
// Maps, flattened extras and arrays are only editable via their container.
fn fields(parent: &str) -> &'static str {
    match parent {
        "" => {
            "$schema version daemon app providers pluginRegistries pluginsEnabled plugins worktrees agents features log"
        }
        "daemon" => {
            "listen hostnames allowedHosts trustedProxies mcp tools usage browserTools git autoArchiveAfterMerge enableTerminalAgentHooks appendSystemPrompt terminalProfiles agentProfiles cors relay serviceProxy auth mcpServer"
        }
        "daemon.mcp" => "enabled injectIntoAgents",
        "daemon.tools" => "enabled groups",
        "daemon.tools.groups" => "orchestration schedules changeRequests browser",
        "daemon.usage" | "daemon.browserTools" => "enabled",
        "daemon.git" => "maxProcessesPerSecond maxProcessConcurrency",
        "daemon.cors" => "allowedOrigins",
        "daemon.relay" => {
            "enabled requireProtectedSecurity endpoint publicEndpoint useTls publicUseTls"
        }
        "daemon.serviceProxy" => "enabled listen publicBaseUrl",
        "daemon.auth" => "password",
        "daemon.mcpServer" => "enabled tunnelProviderId publicUrl auth",
        "daemon.mcpServer.auth" => "bearerTokens oauth defaultPermissions",
        "app" => "baseUrl",
        "providers" => "local",
        "providers.local" => "modelsDir",
        "worktrees" => "root servicePorts",
        "worktrees.servicePorts" => "range portScript",
        "agents" => {
            "providers idleRuntimeCleanup resumeOnStartup resumePrompt catalogRefreshTimeoutMs metadataGeneration skills"
        }
        "agents.metadataGeneration" => "providers instructions",
        "agents.skills" => "selection",
        "agents.skills.selection" => "mode skills",
        "features" => "dictation voiceMode webUi",
        "features.dictation" => "enabled stt",
        "features.voiceMode" => "enabled llm stt turnDetection tts",
        "features.voiceMode.llm" => "provider model",
        "features.voiceMode.turnDetection" => "provider",
        "features.dictation.stt" | "features.voiceMode.stt" => {
            "provider model language apiKey baseUrl confidenceThreshold"
        }
        "features.voiceMode.tts" => "provider model speakerId speed apiKey baseUrl voice",
        "features.webUi" => "enabled distDir",
        "log" => "level format console file",
        "log.console" => "level format",
        "log.file" => "level path rotate",
        "log.file.rotate" => "maxSize maxFiles",
        _ => "",
    }
}

fn parts(path: &str) -> Result<Vec<&str>, ConfigPathError> {
    let mut parent = String::new();
    let mut parts = Vec::new();
    for part in path.split('.') {
        if matches!(part, "" | "__proto__" | "prototype" | "constructor") {
            return Err(ConfigPathError::new(format!(
                "Invalid configuration path: {path}"
            )));
        }
        if !fields(&parent)
            .split_ascii_whitespace()
            .any(|key| key == part)
        {
            return Err(ConfigPathError::new(format!(
                "Unknown configuration path: {path}. Replace its containing object with JSON for dynamic keys."
            )));
        }
        if !parent.is_empty() {
            parent.push('.');
        }
        parent.push_str(part);
        parts.push(part);
    }
    Ok(parts)
}

fn read(home: &Path, defaults: bool) -> Result<Value, ConfigPathError> {
    let file = home.join("config.json");
    let raw = match fs::read_to_string(&file) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(if defaults {
                json!(default_persisted_config())
            } else {
                json!({})
            });
        }
        Err(e) => {
            return Err(ConfigPathError::new(format!(
                "[Config] Failed to read {}: {e}",
                file.display()
            )));
        }
    };
    let input =
        parse_config_json(Path::new("<config-json>"), &raw).map_err(ConfigPathError::new)?;
    let (config, _) = normalize_path_config(input).map_err(ConfigPathError::new)?;
    Ok(config)
}

/// Read the configured value without writing or introducing defaults.
pub fn get_persisted_config_value(
    home: &Path,
    path: Option<&str>,
) -> Result<Option<Value>, ConfigPathError> {
    let config = read(home, false)?;
    let Some(path) = path else {
        return Ok(Some(config));
    };
    Ok(parts(path)?
        .into_iter()
        .try_fold(&config, |v, key| v.get(key))
        .cloned())
}

/// Validate and atomically save a setting, using defaults for a missing file.
pub fn set_persisted_config_value(
    home: &Path,
    path: &str,
    value: Value,
) -> Result<(), ConfigPathError> {
    edit(home, path, Some(value))
}

pub fn unset_persisted_config_value(home: &Path, path: &str) -> Result<(), ConfigPathError> {
    edit(home, path, None)
}

fn edit(home: &Path, path: &str, value: Option<Value>) -> Result<(), ConfigPathError> {
    let mut keys = parts(path)?;
    let leaf = keys.pop().expect("validated path has a leaf");
    let mut config = read(home, true)?;
    if path == "daemon.auth"
        || path.starts_with("daemon.auth.")
        || (path == "daemon"
            && config.pointer("/daemon/auth") != value.as_ref().and_then(|v| v.get("auth")))
    {
        return Err(ConfigPathError::new(
            "Use daemon set-password to change the daemon password.",
        ));
    }
    let mut object = &mut config;
    for key in keys {
        object = object
            .as_object_mut()
            .ok_or_else(|| ConfigPathError::new(format!("Invalid configuration path: {path}")))?
            .entry(key)
            .or_insert_with(|| json!({}));
    }
    let object = object
        .as_object_mut()
        .ok_or_else(|| ConfigPathError::new(format!("Invalid configuration path: {path}")))?;
    if let Some(value) = value {
        object.insert(leaf.to_owned(), value);
    } else {
        object.shift_remove(leaf);
    }
    // A replacement object can itself introduce legacy keys.
    let (config, persisted) = normalize_path_config(config).map_err(ConfigPathError::new)?;
    let data = serde_json::to_string_pretty(&config).map_err(ConfigPathError::new)? + "\n";
    if let Some(listen) = persisted.daemon.and_then(|daemon| daemon.listen) {
        super::listen::validate_listen_syntax(&listen)
            .map_err(|reason| ConfigPathError::new(format!("Invalid daemon.listen: {reason}")))?;
    }
    let file = home.join("config.json");
    write_private_file_atomic(&file, data).map_err(|e| {
        ConfigPathError::new(format!("[Config] Failed to write {}: {e}", file.display()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_edits_preserve_legacy_openai_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let file = home.join("config.json");
        let openai = json!({"apiKey": "legacy-test-key"});
        let config = json!({"providers": {"openai": openai}});
        fs::write(&file, config.to_string()).unwrap();

        set_persisted_config_value(home, "pluginsEnabled", json!(false)).unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(saved["providers"]["openai"], openai);
        unset_persisted_config_value(home, "pluginsEnabled").unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        assert_eq!(saved, config);
    }

    #[test]
    fn canonical_hosts_win_and_migrate_on_unrelated_edit() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let file = home.join("config.json");
        let raw = r#"{"daemon":{"allowedHosts":["old"],"listen":"0","hostnames":true,"auth":{}}}"#;
        fs::write(&file, raw).unwrap();
        let expected = json!({"listen":"0","hostnames":true,"auth":{}});
        assert_eq!(
            get_persisted_config_value(home, None).unwrap().unwrap()["daemon"],
            expected
        );
        assert_eq!(
            get_persisted_config_value(home, Some("daemon.allowedHosts")).unwrap(),
            None
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), raw);
        set_persisted_config_value(home, "pluginsEnabled", json!(false)).unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        assert_eq!(saved["daemon"].to_string(), expected.to_string());
    }

    #[test]
    fn replacement_daemon_migrates_legacy_hosts_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::write(home.join("config.json"), "{}").unwrap();
        set_persisted_config_value(home, "daemon", json!({"allowedHosts":["a"]})).unwrap();
        let saved: Value =
            serde_json::from_slice(&fs::read(home.join("config.json")).unwrap()).unwrap();
        assert_eq!(saved, json!({"daemon":{"hostnames":["a"]}}));
    }

    #[test]
    fn missing_then_edit_and_unset() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        assert_eq!(
            get_persisted_config_value(home, None).unwrap(),
            Some(json!({}))
        );
        assert!(!home.join("config.json").exists());
        let path = "daemon.tools.groups.browser";
        set_persisted_config_value(home, path, json!(true)).unwrap();
        let get = |key| get_persisted_config_value(home, Some(key)).unwrap();
        assert_eq!(get(path), Some(json!(true)));
        assert_eq!(get("version"), Some(json!(1)));
        unset_persisted_config_value(home, path).unwrap();
        assert_eq!(get(path), None);
        set_persisted_config_value(home, "daemon.appendSystemPrompt", json!("true")).unwrap();
        assert_eq!(get("daemon.appendSystemPrompt"), Some(json!("true")));
    }

    #[test]
    fn malformed_listen_leaves_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.json");
        let original = r#"{"version":1,"daemon":{"listen":"0"}}"#;
        fs::write(&file, original).unwrap();
        for listen in ["127.0.0.1:70000", "invalid", "localhost:bad"] {
            for (path, value) in [
                ("daemon.listen", json!(listen)),
                ("daemon", json!({"listen": listen})),
            ] {
                let error = set_persisted_config_value(dir.path(), path, value).unwrap_err();
                assert!(error.message.contains("daemon.listen"));
                assert_eq!(fs::read_to_string(&file).unwrap(), original);
            }
        }
    }

    #[test]
    fn accepts_upstream_listen_targets() {
        let dir = tempfile::tempdir().unwrap();
        for listen in [
            "0.0.0.0:6767",
            "/tmp/paseo.sock",
            "127.0.0.1:6767,localhost:6768",
        ] {
            set_persisted_config_value(dir.path(), "daemon.listen", json!(listen)).unwrap();
            assert_eq!(
                get_persisted_config_value(dir.path(), Some("daemon.listen")).unwrap(),
                Some(json!(listen))
            );
        }
    }

    #[test]
    fn rejected_edits_leave_original_intact() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let file = home.join("config.json");
        let raw = r#"{"daemon":{"auth":{},"allowedHosts":["example.org"]}}"#;
        fs::write(&file, raw).unwrap();
        for path in [
            "",
            "daemon.",
            "daemon..listen",
            "daemon.__proto__",
            "prototype",
            "constructor",
            "daemon.unknown",
            "agents.providers.custom",
            "plugins.foo",
            "daemon.mcp.extra",
        ] {
            assert!(get_persisted_config_value(home, Some(path)).is_err());
            assert!(set_persisted_config_value(home, path, json!(true)).is_err());
            assert!(unset_persisted_config_value(home, path).is_err());
        }
        for path in ["daemon", "daemon.auth", "daemon.auth.password"] {
            assert!(
                unset_persisted_config_value(home, path)
                    .unwrap_err()
                    .message
                    .contains("set-password")
            );
            assert!(set_persisted_config_value(home, path, json!({})).is_err());
        }
        assert!(set_persisted_config_value(home, "daemon.relay.enabled", json!("true")).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), raw);
        set_persisted_config_value(home, "pluginsEnabled", json!(false)).unwrap();
        let saved = get_persisted_config_value(home, None).unwrap().unwrap();
        assert_eq!(
            saved["daemon"],
            json!({"auth": {}, "hostnames": ["example.org"]})
        );
        assert!(saved.get("version").is_none());
    }
}
