use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::model::{AppConfig, DaemonConfig, DaemonCorsConfig, DaemonRelayConfig, PersistedConfig};
use super::normalize::normalize_config_value;
use super::object_shape::validate_config_object_shapes;
use super::validate::{ConfigIssue, validate_persisted_config};
use crate::private_files::{ensure_private_file, write_private_file_atomic};

const CONFIG_FILENAME: &str = "config.json";

#[derive(Debug)]
pub enum ConfigError {
    Io {
        operation: &'static str,
        path: PathBuf,
        message: String,
    },
    InvalidJson {
        path: PathBuf,
        message: String,
    },
    InvalidConfig {
        path: PathBuf,
        issues: Vec<String>,
    },
    InvalidConfigToSave {
        issues: Vec<String>,
    },
}

impl ConfigError {
    pub fn issues(&self) -> Option<&[String]> {
        match self {
            Self::InvalidConfig { issues, .. } | Self::InvalidConfigToSave { issues } => {
                Some(issues)
            }
            Self::Io { .. } | Self::InvalidJson { .. } => None,
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                operation,
                path,
                message,
            } => write!(
                formatter,
                "[Config] Failed to {operation} {}: {message}",
                path.display()
            ),
            Self::InvalidJson { path, message } => write!(
                formatter,
                "[Config] Invalid JSON in {}: {message}",
                path.display()
            ),
            Self::InvalidConfig { path, issues } => write!(
                formatter,
                "[Config] Invalid config in {}:\n{}",
                path.display(),
                format_issues(issues)
            ),
            Self::InvalidConfigToSave { issues } => write!(
                formatter,
                "[Config] Invalid config to save:\n{}",
                format_issues(issues)
            ),
        }
    }
}

impl Error for ConfigError {}

fn format_issues(issues: &[String]) -> String {
    issues
        .iter()
        .map(|issue| format!("  - {issue}"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn default_persisted_config() -> PersistedConfig {
    PersistedConfig {
        version: Some(1),
        daemon: Some(DaemonConfig {
            listen: Some("127.0.0.1:6767".to_owned()),
            cors: Some(DaemonCorsConfig {
                allowed_origins: Some(vec!["https://app.paseo.sh".to_owned()]),
            }),
            relay: Some(DaemonRelayConfig {
                enabled: Some(false),
                ..DaemonRelayConfig::default()
            }),
            ..DaemonConfig::default()
        }),
        app: Some(AppConfig {
            base_url: Some("https://app.paseo.sh".to_owned()),
        }),
        ..PersistedConfig::default()
    }
}

pub fn load_persisted_config(paseo_home: impl AsRef<Path>) -> Result<PersistedConfig, ConfigError> {
    let paseo_home = paseo_home.as_ref();
    let config_path = config_path(paseo_home);
    if !config_path.exists() {
        let data = serialize_config_value(&default_persisted_config());
        write_private_file_atomic(&config_path, data.as_bytes()).map_err(|error| {
            ConfigError::Io {
                operation: "initialize",
                path: config_path.clone(),
                message: error.to_string(),
            }
        })?;
    }

    ensure_private_file(&config_path);
    let bytes = fs::read(&config_path).map_err(|error| ConfigError::Io {
        operation: "read",
        path: config_path.clone(),
        message: error.to_string(),
    })?;
    let raw = String::from_utf8_lossy(&bytes);
    parse_config_file(&config_path, &raw).map(|parsed| parsed.config)
}

/// Read config without creating a home or writing defaults. When missing,
/// return either the upstream default or an empty object according to
/// `defaults_if_missing`.
pub fn read_persisted_config(
    paseo_home: impl AsRef<Path>,
    defaults_if_missing: bool,
) -> Result<PersistedConfig, ConfigError> {
    Ok(match read_persisted_config_document(paseo_home)? {
        Some((_, config)) => config,
        None if defaults_if_missing => default_persisted_config(),
        None => PersistedConfig::default(),
    })
}

/// Return the original document alongside its validated, normalized model.
/// Partial edits can preserve legacy and loose keys without reading the file twice.
pub fn read_persisted_config_document(
    paseo_home: impl AsRef<Path>,
) -> Result<Option<(Value, PersistedConfig)>, ConfigError> {
    let config_path = config_path(paseo_home.as_ref());
    let bytes = match fs::read(&config_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => {
            return Err(ConfigError::Io {
                operation: "read",
                path: config_path,
                message: error.to_string(),
            });
        }
    };
    let raw = String::from_utf8_lossy(&bytes);
    parse_config_document(&config_path, &raw).map(|(raw, parsed)| Some((raw, parsed.config)))
}

pub fn save_persisted_config(
    paseo_home: impl AsRef<Path>,
    config: &PersistedConfig,
) -> Result<(), ConfigError> {
    let config_path = config_path(paseo_home.as_ref());
    let data = serialize_persisted_config(config)?;
    validate_existing_config_before_save(&config_path)?;
    write_private_file_atomic(&config_path, data.as_bytes()).map_err(|error| ConfigError::Io {
        operation: "write",
        path: config_path,
        message: error.to_string(),
    })
}

fn validate_existing_config_before_save(config_path: &Path) -> Result<(), ConfigError> {
    let bytes = match fs::read(config_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(ConfigError::Io {
                operation: "read",
                path: config_path.to_path_buf(),
                message: error.to_string(),
            });
        }
    };
    let raw = String::from_utf8_lossy(&bytes);
    parse_config_file(config_path, &raw).map(|_| ())
}

pub fn parse_persisted_config_str(raw: &str) -> Result<PersistedConfig, ConfigError> {
    parse_persisted_config_str_with_warnings(raw).map(|parsed| parsed.config)
}

pub fn parse_persisted_config_str_with_warnings(
    raw: &str,
) -> Result<ParsedPersistedConfig, ConfigError> {
    parse_config_file(Path::new("<config-json>"), raw)
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedPersistedConfig {
    pub config: PersistedConfig,
    /// Non-secret compatibility warnings produced when legacy speech-provider
    /// credentials cannot be folded into any selected OpenAI use site.
    pub warnings: Vec<String>,
}

fn parse_config_file(config_path: &Path, raw: &str) -> Result<ParsedPersistedConfig, ConfigError> {
    parse_config_document(config_path, raw).map(|(_, parsed)| parsed)
}

fn parse_config_document(
    config_path: &Path,
    raw: &str,
) -> Result<(Value, ParsedPersistedConfig), ConfigError> {
    let parsed = parse_config_json(config_path, raw)?;
    let validated = parse_config_value(&parsed).map_err(|issues| ConfigError::InvalidConfig {
        path: config_path.to_path_buf(),
        issues,
    })?;
    Ok((parsed, validated))
}

pub(super) fn parse_config_json(config_path: &Path, raw: &str) -> Result<Value, ConfigError> {
    parse_config_text(raw).map_err(|error| ConfigError::InvalidJson {
        path: config_path.to_path_buf(),
        message: error,
    })
}

fn parse_config_value(parsed: &Value) -> Result<ParsedPersistedConfig, Vec<String>> {
    let (normalized, warnings) = normalize_config_value(parsed);
    validate_normalized_config(normalized, warnings)
}

/// Keep the JSON representation for path edits, including loose fields and key order.
pub(super) fn normalize_path_config(
    mut config: Value,
) -> Result<(Value, PersistedConfig), ConfigError> {
    // Validate the normalized model, but keep legacy credentials in the editable JSON.
    let parsed = parse_config_value(&config)
        .map_err(|issues| ConfigError::InvalidConfig {
            path: PathBuf::from("<config-json>"),
            issues,
        })?
        .config;
    // Host compatibility runs after validation. Use its result for precedence.
    if let Some(daemon) = config.get_mut("daemon").and_then(Value::as_object_mut)
        && let Some(hostnames) = parsed.daemon.as_ref().and_then(|d| d.hostnames.as_ref())
        && daemon.shift_remove("allowedHosts").is_some()
    {
        daemon.insert("hostnames".into(), serde_json::json!(hostnames));
    }
    Ok((config, parsed))
}

fn validate_normalized_config(
    normalized: Value,
    warnings: Vec<String>,
) -> Result<ParsedPersistedConfig, Vec<String>> {
    if let Err(issue) = validate_config_object_shapes(&normalized) {
        return Err(vec![format_config_issue(issue)]);
    }
    let mut config = match serde_path_to_error::deserialize::<_, PersistedConfig>(normalized) {
        Ok(config) => config,
        Err(error) => {
            let path = error.path().to_string();
            let inner = error.inner().to_string();
            let issue = if path.is_empty() {
                inner
            } else {
                format!("{path}: {inner}")
            };
            return Err(vec![issue]);
        }
    };
    let issues = validate_persisted_config(&config);
    if !issues.is_empty() {
        return Err(issues.into_iter().map(format_config_issue).collect());
    }
    config.apply_input_transforms();
    Ok(ParsedPersistedConfig { config, warnings })
}

fn format_config_issue(issue: ConfigIssue) -> String {
    if issue.path.is_empty() {
        issue.message
    } else {
        format!("{}: {}", issue.path, issue.message)
    }
}

fn parse_config_text(raw: &str) -> Result<Value, String> {
    let without_bom = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    serde_json::from_str(without_bom).map_err(|error| error.to_string())
}

fn serialize_persisted_config(config: &PersistedConfig) -> Result<String, ConfigError> {
    let mut input = config.clone();
    input.apply_input_transforms();
    let value = serde_json::to_value(&input).map_err(|error| ConfigError::InvalidConfigToSave {
        issues: vec![error.to_string()],
    })?;
    let normalized = parse_config_value(&value)
        .map_err(|issues| ConfigError::InvalidConfigToSave { issues })?
        .config;
    let serialized = serialize_config_value(&normalized);
    validate_serialized_config_for_save(&serialized)?;
    Ok(serialized)
}

fn validate_serialized_config_for_save(serialized: &str) -> Result<(), ConfigError> {
    let parsed =
        parse_config_text(serialized).map_err(|error| ConfigError::InvalidConfigToSave {
            issues: vec![error],
        })?;
    parse_config_value(&parsed).map_err(|issues| ConfigError::InvalidConfigToSave { issues })?;
    Ok(())
}

fn serialize_config_value(config: &PersistedConfig) -> String {
    // PersistedConfig contains only string-keyed maps and finite JSON numbers,
    // so serialization cannot fail in practice. If a future schema change makes
    // it fail, treating it as a bug is safer than writing partial state.
    serde_json::to_string_pretty(config).expect("persisted config must be JSON serializable") + "\n"
}

fn config_path(paseo_home: &Path) -> PathBuf {
    paseo_home.join(CONFIG_FILENAME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use crate::config::model::{
        DaemonMcpConfig, ServicePortAllocation, SpeechProviderId, SpeechSttConfig, SpeechTtsConfig,
        TrueOrStringList, WorktreesConfig,
    };
    use serde_json::json;

    fn fixture(name: &str) -> String {
        fs::read_to_string(
            crate::test_paths::manifest_dir()
                .join("../../tests/fixtures/config")
                .join(name),
        )
        .expect("config fixture must be readable")
    }

    fn replacement_with_port_script(port_script: &str) -> PersistedConfig {
        PersistedConfig {
            worktrees: Some(WorktreesConfig {
                service_ports: Some(ServicePortAllocation {
                    port_script: Some(port_script.to_owned()),
                    ..ServicePortAllocation::default()
                }),
                ..WorktreesConfig::default()
            }),
            ..PersistedConfig::default()
        }
    }

    fn deeply_nested_value(depth: usize) -> Value {
        let mut value = json!({ "leaf": true });
        for _ in 0..depth {
            let mut object = serde_json::Map::new();
            object.insert("nested".to_owned(), value);
            value = Value::Object(object);
        }
        value
    }

    fn replacement_with_deep_mcp_passthrough(depth: usize) -> PersistedConfig {
        let mut extra = serde_json::Map::new();
        extra.insert("futureKey".to_owned(), deeply_nested_value(depth));
        PersistedConfig {
            daemon: Some(DaemonConfig {
                mcp: Some(DaemonMcpConfig {
                    enabled: Some(true),
                    extra,
                    ..DaemonMcpConfig::default()
                }),
                ..DaemonConfig::default()
            }),
            ..PersistedConfig::default()
        }
    }

    #[test]
    fn missing_config_is_initialized_with_upstream_default_bytes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = load_persisted_config(temp.path()).expect("default config must load");
        assert_eq!(config, default_persisted_config());
        let written = fs::read_to_string(temp.path().join("config.json")).expect("written config");
        assert_eq!(written, fixture("default.json"));
        assert!(written.ends_with('\n'));
    }

    #[cfg(unix)]
    #[test]
    fn load_repairs_config_file_permissions_without_changing_existing_home_mode() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let existing_home_mode = 0o750;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(existing_home_mode))
            .expect("chmod existing home");
        let path = temp.path().join("config.json");
        fs::write(&path, "{}\n").expect("seed config");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("chmod zero");
        load_persisted_config(temp.path()).expect("mode-zero config is repaired before reading");
        assert_eq!(
            fs::metadata(&path).expect("metadata").permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(temp.path())
                .expect("home metadata")
                .permissions()
                .mode()
                & 0o777,
            existing_home_mode
        );
    }

    #[test]
    fn malformed_json_errors_and_never_rewrites_the_original_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("config.json");
        let malformed = "{\"version\":1,";
        fs::write(&path, malformed).expect("seed malformed config");
        let error = load_persisted_config(temp.path()).expect_err("malformed config must fail");
        assert!(error.to_string().contains("[Config] Invalid JSON in"));
        assert_eq!(
            fs::read_to_string(&path).expect("original bytes"),
            malformed
        );
    }

    #[test]
    fn strict_unknown_fields_are_rejected() {
        let root_error = parse_persisted_config_str(r#"{"unknown":true}"#)
            .expect_err("unknown root field must fail");
        assert!(matches!(root_error, ConfigError::InvalidConfig { .. }));

        let nested_error =
            parse_persisted_config_str(r#"{"daemon":{"listen":"127.0.0.1:6767","surprise":1}}"#)
                .expect_err("unknown daemon field must fail");
        assert!(matches!(nested_error, ConfigError::InvalidConfig { .. }));
    }

    #[test]
    fn utf8_bom_notepad_config_is_accepted_without_changing_schema_rules() {
        let parsed = parse_persisted_config_str(&fixture("bom-crlf-notepad.json"))
            .expect("BOM-prefixed config must parse");
        assert_eq!(parsed.version, Some(1));
        assert_eq!(
            parsed.daemon.and_then(|daemon| daemon.listen),
            Some("127.0.0.1:6767".to_owned())
        );
    }

    #[test]
    fn speech_legacy_credentials_are_folded_without_logging_secret_values() {
        let parsed =
            parse_persisted_config_str_with_warnings(&fixture("legacy-openai-speech.json"))
                .expect("legacy speech config must parse");
        assert!(parsed.warnings.iter().all(|warning| {
            !warning.contains("shared-secret")
                && !warning.contains("stt-secret")
                && !warning.contains("tts-secret")
        }));

        let features = parsed.config.features.expect("features");
        let dictation = features.dictation.expect("dictation");
        let Some(SpeechSttConfig::Openai {
            api_key,
            base_url,
            confidence_threshold,
            ..
        }) = dictation.stt
        else {
            panic!("dictation stt must normalize to openai");
        };
        assert_eq!(api_key.as_deref(), Some("stt-secret"));
        assert_eq!(base_url.as_deref(), Some("https://api.example.test/v1"));
        assert_eq!(confidence_threshold, Some(0.4));

        let voice_mode = features.voice_mode.expect("voice mode");
        let Some(SpeechTtsConfig::Openai { voice, .. }) = voice_mode.tts else {
            panic!("voice-mode tts must normalize to openai");
        };
        assert_eq!(voice.as_deref(), Some("alloy"));

        let providers = parsed.config.providers.expect("providers");
        assert_eq!(
            providers.local.and_then(|local| local.models_dir),
            Some("/models".to_owned())
        );
    }

    #[test]
    fn legacy_agent_provider_settings_are_migrated_at_the_file_boundary() {
        let parsed = parse_persisted_config_str(&fixture("legacy-agent-providers.json"))
            .expect("legacy provider config must parse");
        let providers = parsed
            .agents
            .and_then(|agents| agents.providers)
            .expect("agent providers");

        let goose = providers.get("goose").expect("goose");
        assert!(goose.extends.is_none());
        assert!(goose.description.is_none());
        assert!(goose.command.is_none());
        assert_eq!(goose.label.as_deref(), Some("Goose"));

        let hermes = providers.get("hermes").expect("hermes");
        assert!(hermes.extends.is_none());
        assert_eq!(
            hermes
                .command
                .as_ref()
                .expect("hermes command")
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["custom-hermes", "acp", "--flag"]
        );

        let codex = providers.get("codex").expect("codex");
        assert_eq!(
            codex
                .command
                .as_ref()
                .expect("codex command")
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["codex-custom", "--fast"]
        );
        assert_eq!(
            codex
                .env
                .as_ref()
                .and_then(|env| env.get("A"))
                .map(String::as_str),
            Some("B")
        );
        assert!(codex.disallowed_tools.is_none());
    }

    #[test]
    fn typed_config_record_maps_are_parsed() {
        let parsed = parse_persisted_config_str(
            r#"{
              "pluginRegistries": {
                "registry.example.test": {"authorization": "token"}
              },
              "plugins": {
                "example": {"source": "directory", "path": "/plugins/example", "enabled": true}
              },
              "agents": {
                "providers": {
                  "claude": {"env": {"A": "B"}, "options": {"nested": true}}
                }
              }
            }"#,
        )
        .expect("typed record maps must parse");

        let registries = parsed.plugin_registries.expect("plugin registries");
        assert_eq!(
            registries
                .get("registry.example.test")
                .map(|registry| registry.authorization.as_str()),
            Some("token")
        );
        let plugins = parsed.plugins.expect("plugins");
        let example = plugins.get("example").expect("example plugin");
        assert_eq!(example.source, "directory");
        assert_eq!(example.path, "/plugins/example");
        assert_eq!(example.enabled, Some(true));

        let providers = parsed
            .agents
            .and_then(|agents| agents.providers)
            .expect("providers");
        let claude = providers.get("claude").expect("claude provider");
        assert_eq!(
            claude
                .env
                .as_ref()
                .and_then(|env| env.get("A"))
                .map(String::as_str),
            Some("B")
        );
        assert_eq!(
            claude
                .options
                .as_ref()
                .and_then(|options| options.get("nested")),
            Some(&json!(true))
        );
    }

    #[test]
    fn mcp_passthrough_survives_but_usage_unknown_keys_are_stripped() {
        let parsed = parse_persisted_config_str(
            r#"{
              "daemon": {
                "mcp": {"enabled": true, "futureKey": {"nested": 1}},
                "usage": {"enabled": false, "futureKey": true}
              }
            }"#,
        )
        .expect("config must parse");
        let daemon = parsed.daemon.expect("daemon");
        assert_eq!(
            daemon
                .mcp
                .as_ref()
                .and_then(|mcp| mcp.extra.get("futureKey")),
            Some(&json!({"nested": 1}))
        );
        assert_eq!(daemon.usage.expect("usage").enabled, Some(false));
    }

    #[test]
    fn semantic_validation_rejects_invalid_bcrypt_and_service_port_ranges() {
        let bcrypt_error =
            parse_persisted_config_str(r#"{"daemon":{"auth":{"password":"not-a-bcrypt-hash"}}}"#)
                .expect_err("invalid bcrypt hash must fail");
        assert!(bcrypt_error.to_string().contains("daemon.auth.password"));

        let range_error =
            parse_persisted_config_str(r#"{"worktrees":{"servicePorts":{"range":"9000-8000"}}}"#)
                .expect_err("reversed service range must fail");
        assert!(
            range_error
                .to_string()
                .contains("worktrees.servicePorts.range")
        );
    }

    #[test]
    fn save_uses_two_space_json_and_exactly_one_trailing_newline() {
        let temp = tempfile::tempdir().expect("tempdir");
        save_persisted_config(temp.path(), &default_persisted_config()).expect("save");
        let written = fs::read_to_string(temp.path().join("config.json")).expect("saved config");
        assert_eq!(written, fixture("default.json"));
        assert!(!written.ends_with("\n\n"));
    }

    #[test]
    fn save_validates_and_preserves_an_invalid_existing_config() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("config.json");

        let malformed = "{\"version\":1,";
        fs::write(&path, malformed).expect("seed malformed config");
        let error = save_persisted_config(temp.path(), &default_persisted_config())
            .expect_err("malformed destination must not be replaced");
        assert!(matches!(error, ConfigError::InvalidJson { .. }));
        assert_eq!(
            fs::read_to_string(&path).expect("destination bytes"),
            malformed
        );

        let newer = "{\"version\":2}\n";
        fs::write(&path, newer).expect("seed newer config");
        let error = save_persisted_config(temp.path(), &default_persisted_config())
            .expect_err("newer destination must not be replaced");
        assert!(matches!(error, ConfigError::InvalidConfig { .. }));
        assert_eq!(fs::read_to_string(&path).expect("destination bytes"), newer);
    }

    #[test]
    fn save_can_replace_a_valid_existing_config() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(temp.path().join("config.json"), "{}\n").expect("seed valid config");
        save_persisted_config(temp.path(), &default_persisted_config()).expect("save");
        assert_eq!(
            fs::read_to_string(temp.path().join("config.json")).expect("saved config"),
            fixture("default.json")
        );
    }

    #[test]
    fn excessive_deep_passthrough_is_rejected_before_original_bytes_are_replaced() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("config.json");
        let existing = "{\n  \"version\": 1\n}\n";
        fs::write(&path, existing).expect("seed existing config");

        let error = save_persisted_config(temp.path(), &replacement_with_deep_mcp_passthrough(256))
            .expect_err("passthrough deeper than the load parser limit must fail");
        assert!(matches!(error, ConfigError::InvalidConfigToSave { .. }));
        assert!(error.to_string().contains("recursion limit exceeded"));
        assert_eq!(fs::read_to_string(&path).expect("existing bytes"), existing);
    }

    #[test]
    fn deep_passthrough_within_load_parser_depth_round_trips() {
        let temp = tempfile::tempdir().expect("tempdir");
        let replacement = replacement_with_deep_mcp_passthrough(100);
        save_persisted_config(temp.path(), &replacement).expect("deep passthrough must save");

        let written = fs::read_to_string(temp.path().join("config.json")).expect("saved config");
        assert!(written.ends_with('\n'));
        assert!(!written.ends_with("\n\n"));
        assert_eq!(
            load_persisted_config(temp.path()).expect("saved deep passthrough must load"),
            replacement
        );
    }

    #[test]
    fn whitespace_only_replacement_fails_without_changing_existing_bytes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("config.json");
        let existing = "{\n  \"version\": 1\n}\n";
        fs::write(&path, existing).expect("seed existing config");

        let error = save_persisted_config(temp.path(), &replacement_with_port_script(" \t\n"))
            .expect_err("whitespace-only portScript must fail before replacement");
        assert!(matches!(error, ConfigError::InvalidConfigToSave { .. }));
        assert!(
            error
                .to_string()
                .contains("worktrees.servicePorts.portScript")
        );
        assert_eq!(fs::read_to_string(&path).expect("existing bytes"), existing);
    }

    #[test]
    fn valid_replacement_is_normalized_identically_to_a_load_save_cycle() {
        let replacement_home = tempfile::tempdir().expect("replacement tempdir");
        save_persisted_config(
            replacement_home.path(),
            &replacement_with_port_script("  /usr/bin/portmake  "),
        )
        .expect("valid replacement must save");
        let replacement_bytes = fs::read_to_string(replacement_home.path().join("config.json"))
            .expect("replacement bytes");

        let loaded = parse_persisted_config_str(
            r#"{"worktrees":{"servicePorts":{"portScript":"  /usr/bin/portmake  "}}}"#,
        )
        .expect("raw equivalent must load");
        let load_save_home = tempfile::tempdir().expect("load/save tempdir");
        save_persisted_config(load_save_home.path(), &loaded).expect("load/save cycle");
        let load_save_bytes =
            fs::read_to_string(load_save_home.path().join("config.json")).expect("load/save bytes");

        assert_eq!(replacement_bytes, load_save_bytes);
        assert_eq!(
            replacement_bytes,
            concat!(
                "{\n",
                "  \"worktrees\": {\n",
                "    \"servicePorts\": {\n",
                "      \"portScript\": \"/usr/bin/portmake\"\n",
                "    }\n",
                "  }\n",
                "}\n"
            )
        );
    }

    #[test]
    fn invalid_replacement_is_not_partially_normalized_or_written() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut replacement = replacement_with_port_script("  /usr/bin/portmake  ");
        replacement.version = Some(2);

        let error = save_persisted_config(temp.path(), &replacement)
            .expect_err("invalid replacement must fail");
        assert!(matches!(error, ConfigError::InvalidConfigToSave { .. }));
        assert!(error.to_string().contains("version"));
        assert!(!temp.path().join("config.json").exists());
        assert_eq!(
            fs::read_dir(temp.path())
                .expect("home directory entries")
                .count(),
            0
        );
    }

    #[test]
    fn null_is_not_accepted_as_an_optional_field_value() {
        for raw in [r#"{"daemon":{"listen":null}}"#, r#"{"version":null}"#] {
            let error = parse_persisted_config_str(raw)
                .expect_err("null must not mean an absent optional field");
            assert!(matches!(error, ConfigError::InvalidConfig { .. }));
        }
    }

    #[test]
    fn arrays_are_rejected_where_config_objects_are_required() {
        let root_error = parse_persisted_config_str("[]").expect_err("root array must fail");
        assert!(root_error.to_string().contains("expected an object"));

        for (raw, path) in [
            (r#"{"daemon":[]}"#, "daemon"),
            (
                r#"{"daemon":{"tools":{"groups":[]}}}"#,
                "daemon.tools.groups",
            ),
            (
                r#"{"agents":{"providers":{"claude":[]}}}"#,
                "agents.providers.claude",
            ),
            (
                r#"{"agents":{"providers":{"claude":{"models":[[]]}}}}"#,
                "agents.providers.claude.models.0",
            ),
            (r#"{"plugins":{"example":[]}}"#, "plugins.example"),
            (
                r#"{"features":{"voiceMode":{"tts":[]}}}"#,
                "features.voiceMode.tts",
            ),
            (r#"{"log":{"file":{"rotate":[]}}}"#, "log.file.rotate"),
        ] {
            let error =
                parse_persisted_config_str(raw).expect_err("array object boundary must fail");
            let expected = format!("{path}: expected an object");
            assert!(
                error.to_string().contains(expected.as_str()),
                "expected {path} object error, got {error}"
            );
        }
    }

    #[test]
    fn empty_object_is_a_valid_config() {
        assert_eq!(
            parse_persisted_config_str("{}").expect("empty config"),
            PersistedConfig::default()
        );
        assert_eq!(
            parse_persisted_config_str("{}\n").expect("trailing whitespace config"),
            PersistedConfig::default()
        );
        let value: Value = serde_json::from_str("{}").expect("json");
        assert_eq!(value, json!({}));
    }

    #[test]
    fn allowed_hosts_folds_into_hostnames_only_when_hostnames_is_absent() {
        let folded = parse_persisted_config_str(r#"{"daemon":{"allowedHosts":["example.test"]}}"#)
            .expect("legacy allowedHosts");
        assert_eq!(
            folded.daemon.expect("daemon").hostnames,
            Some(TrueOrStringList::Strings(vec!["example.test".to_owned()]))
        );

        let explicit = parse_persisted_config_str(
            r#"{"daemon":{"allowedHosts":["legacy.test"],"hostnames":true}}"#,
        )
        .expect("explicit hostnames win");
        assert_eq!(
            explicit.daemon.expect("daemon").hostnames,
            Some(TrueOrStringList::Bool(true))
        );
    }

    #[test]
    fn turn_detection_provider_is_trimmed_and_lowercased_like_zod() {
        let parsed = parse_persisted_config_str(
            r#"{"features":{"voiceMode":{"turnDetection":{"provider":" OpenAI "}}}}"#,
        )
        .expect("turn detection");
        assert_eq!(
            parsed
                .features
                .and_then(|features| features.voice_mode)
                .and_then(|voice| voice.turn_detection)
                .and_then(|turn| turn.provider),
            Some(SpeechProviderId::Openai)
        );
    }

    #[test]
    fn integer_valued_json_numbers_match_javascript_int_semantics() {
        let parsed = parse_persisted_config_str(
            r#"{"version":1.0,"daemon":{"git":{"maxProcessesPerSecond":2.0}}}"#,
        )
        .expect("1.0 is the same JavaScript number as 1");
        assert_eq!(parsed.version, Some(1));
        assert_eq!(
            parsed
                .daemon
                .and_then(|daemon| daemon.git)
                .and_then(|git| git.max_processes_per_second),
            Some(2)
        );
    }

    #[test]
    fn custom_acp_provider_requires_command_and_label() {
        let missing_command = parse_persisted_config_str(
            r#"{"agents":{"providers":{"custom":{"extends":"acp","label":"Custom"}}}}"#,
        )
        .expect_err("acp provider without command must fail");
        assert!(missing_command.to_string().contains("must declare command"));

        let missing_label = parse_persisted_config_str(
            r#"{"agents":{"providers":{"custom":{"extends":"claude","command":["x"]}}}}"#,
        )
        .expect_err("custom extending provider without label must fail");
        assert!(missing_label.to_string().contains("must declare label"));
    }

    #[test]
    fn bundled_and_extended_providers_validate() {
        let valid = parse_persisted_config_str(
            r#"{"agents":{"providers":{
                "antigravity":{"enabled":true},
                "muse":{"enabled":true},
                "fx":{"enabled":true},
                "goose":{"enabled":true},
                "hermes":{"enabled":true},
                "hoplite":{"enabled":true},
                "codex-alt":{"extends":"codex","label":"Codex Alt"},
                "my-acp":{"extends":"acp","label":"My ACP","command":["my-agent","acp"]}
            }}}"#,
        )
        .expect("bundled and derived providers must validate");
        let providers = valid.agents.and_then(|a| a.providers).expect("providers");
        assert_eq!(providers.len(), 8);

        // A plugin can register the base later. An instance keeps what is its own.
        let config = |fields: &str| {
            format!(
                r#"{{"agents":{{"providers":{{"work":{{"extends":"from-a-plugin"{fields}}}}}}}}}"#
            )
        };
        let instance = r#","label":"Work","instanceDir":true,"instanceSettings":{"region":"us"}"#;
        let valid = parse_persisted_config_str(&config(instance)).expect("a plugin's provider");
        let work = &valid.agents.unwrap().providers.unwrap()["work"];
        assert_eq!(work.instance_dir, Some(true));
        assert_eq!(work.instance_settings.as_ref().unwrap()["region"], "us");
        for (fields, expected) in [
            ("", "must declare label"),
            (r#","label":"Work","instanceDir":false"#, "expected true"),
            (
                r#","label":"Work","instanceSettings":[]"#,
                "instanceSettings",
            ),
        ] {
            let error = parse_persisted_config_str(&config(fields)).expect_err(fields);
            assert!(error.to_string().contains(expected), "{error}");
        }
    }
}
