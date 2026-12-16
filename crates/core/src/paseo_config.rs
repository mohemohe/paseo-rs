//! Runtime projection and editing rules for a repository's `paseo.json`.
//! Editors keep the raw object, including keys this version does not interpret.

use std::{collections::BTreeMap, fs, io, path::Path};

use crate::config::ServicePortAllocation;
use serde_json::{Value, json};

pub const MAX_PASEO_CONFIG_BYTES: u64 = 256 * 1024;

/// Includes filesystem errors and malformed JSON (`InvalidData`).
pub type PaseoConfigError = io::Error;

#[derive(Debug, Default, PartialEq)]
pub struct PaseoConfig {
    pub worktree: WorktreeConfig,
    /// Script declaration order for workspace service allocation.
    pub script_order: Vec<String>,
    pub scripts: BTreeMap<String, ScriptConfig>,
}

#[derive(Debug, Default, PartialEq)]
pub struct WorktreeConfig {
    pub service_ports: Option<ServicePortAllocation>,
    pub terminals: Vec<WorktreeTerminal>,
    pub setup: Vec<String>,
    pub teardown: Vec<String>,
    /// None selects the caller's default timeout.
    pub teardown_timeout_ms: Option<u64>,
}

#[derive(Debug, PartialEq)]
pub struct WorktreeTerminal {
    pub name: Option<String>,
    pub command: String,
}

#[derive(Debug, PartialEq)]
pub struct ScriptConfig {
    pub command: String,
    /// Only type "service" enables service behavior and an optional port.
    pub service: bool,
    pub port: Option<f64>,
}

/// Missing files return None. As in upstream, malformed entries are ignored
/// independently so that a bad script doesn't disable worktree setup.
pub fn load_paseo_config(repo_root: &Path) -> Result<Option<PaseoConfig>, PaseoConfigError> {
    let path = repo_root.join("paseo.json");
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !metadata.is_file() || metadata.len() > MAX_PASEO_CONFIG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid paseo.json file",
        ));
    }
    let raw: Value = serde_json::from_slice(&fs::read(path)?)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut config = PaseoConfig::default();
    let mut wt = raw["worktree"].clone();
    if valid_service_ports(&mut wt) {
        config.worktree = WorktreeConfig {
            service_ports: wt.get("servicePorts").map(|ports| ServicePortAllocation {
                range: ports["range"].as_str().map(str::to_owned),
                port_script: ports["portScript"].as_str().map(str::to_owned),
            }),
            terminals: wt["terminals"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|entry| {
                    let text = |key: &str| {
                        entry[key]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    };
                    Some(WorktreeTerminal {
                        name: text("name"),
                        command: text("command")?,
                    })
                })
                .collect(),
            setup: lifecycle_commands(&wt["setup"]),
            teardown: lifecycle_commands(&wt["teardown"]),
            teardown_timeout_ms: wt["teardownTimeoutMs"]
                .as_f64()
                .filter(|ms| ms.fract() == 0.0 && (1.0..=2_147_483_647.0).contains(ms))
                .map(|ms| ms as u64),
        };
    }
    if let Some(scripts) = raw["scripts"].as_object() {
        for (name, entry) in scripts {
            let Some(command) = entry["command"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let service = entry["type"] == "service";
            let port = entry["port"].as_f64().filter(|_| service);
            config.script_order.push(name.clone());
            config.scripts.insert(
                name.clone(),
                ScriptConfig {
                    command: command.to_owned(),
                    service,
                    port,
                },
            );
        }
    }
    Ok(Some(config))
}

/// Drop blanks and non-strings but preserve whitespace in each shell command.
pub fn lifecycle_commands(value: &Value) -> Vec<String> {
    let entries = value
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(value));
    entries
        .iter()
        .filter_map(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

fn valid_service_ports(worktree: &mut Value) -> bool {
    let Some(ports) = worktree.get_mut("servicePorts") else {
        return true;
    };
    if ports.get("range").is_none() && ports.get("portScript").is_none() {
        return false;
    }
    for key in ["range", "portScript"] {
        let Some(field) = ports.get_mut(key) else {
            continue;
        };
        let Some(text) = field.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        if key == "range" {
            let port = |s: &str| s.len() <= 5 && s.bytes().all(|b| b.is_ascii_digit());
            let Some((a, b)) = text.split_once('-') else {
                return false;
            };
            if !port(a)
                || !port(b)
                || !matches!((a.parse::<u16>(), b.parse::<u16>()), (Ok(start), Ok(end)) if start > 0 && start <= end)
            {
                return false;
            }
        }
        *field = Value::String(text.to_owned());
    }
    true
}

/// Apply the stricter raw editing schema, including metadata fallback values.
/// Returns false when the document cannot be edited through the config RPC.
pub fn validate_for_edit(raw: &mut Value) -> bool {
    if !raw.is_object() {
        return false;
    }
    if let Some(wt) = raw.get_mut("worktree") {
        if !wt.is_object() || !valid_service_ports(wt) {
            return false;
        }
        for key in ["setup", "teardown"] {
            if let Some(v) = wt.get(key)
                && !v.is_string()
                && !v.as_array().is_some_and(|a| a.iter().all(Value::is_string))
            {
                return false;
            }
        }
    }
    if let Some(scripts) = raw.get("scripts")
        && !scripts
            .as_object()
            .is_some_and(|o| o.values().all(Value::is_object))
    {
        return false;
    }
    if let Some(metadata) = raw.get_mut("metadataGeneration") {
        if !metadata.is_object() {
            *metadata = json!({});
        }
        for key in ["title", "branchName", "commitMessage", "pullRequest"] {
            if let Some(entry) = metadata.get_mut(key)
                && (!entry.is_object() || entry.get("instructions").is_some_and(|v| !v.is_string()))
            {
                *entry = json!({});
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_ports_and_terminals() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("paseo.json"), json!({"worktree":{
            "servicePorts":{"range":" 80-90 ","portScript":" ./pick "},
            "terminals":[null,{"command":1},{"command":" "},{"name":" dev ","command":" run "},{"name":" ","command":"watch"}]
        }}).to_string()).unwrap();
        let wt = load_paseo_config(tmp.path()).unwrap().unwrap().worktree;
        assert_eq!(
            wt.service_ports,
            Some(ServicePortAllocation {
                range: Some("80-90".into()),
                port_script: Some("./pick".into())
            })
        );
        assert_eq!(
            wt.terminals,
            [
                WorktreeTerminal {
                    name: Some("dev".into()),
                    command: "run".into()
                },
                WorktreeTerminal {
                    name: None,
                    command: "watch".into()
                }
            ]
        );
    }

    #[test]
    fn runtime_skips_bad_entries_and_preserves_command_whitespace() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(load_paseo_config(tmp.path()).unwrap(), None);
        let path = tmp.path().join("paseo.json");
        fs::write(&path, "{").unwrap();
        assert!(load_paseo_config(tmp.path()).is_err());
        let mut raw = json!({"worktree":{"setup":["  ", 42, " echo ok "],"teardown":"stop","teardownTimeoutMs":500},
            "scripts":{"invalid":null,"blank":{"command":" "},"task":{"command":" build ","port":80},
                "web":{"type":"service","command":"serve","port":8080}}});
        fs::write(path, raw.to_string()).unwrap();
        assert!(!validate_for_edit(&mut raw));
        let config = load_paseo_config(tmp.path()).unwrap().unwrap();
        assert_eq!(config.worktree.setup, [" echo ok "]);
        assert_eq!(config.worktree.teardown, ["stop"]);
        assert_eq!(config.worktree.teardown_timeout_ms, Some(500));
        assert_eq!(config.scripts.len(), 2);
        assert_eq!(config.scripts["task"].command, "build");
        assert_eq!(config.scripts["task"].port, None);
        assert_eq!(config.scripts["web"].port, Some(8080.0));
    }

    #[test]
    fn edit_schema_validates_ports_and_normalizes_metadata() {
        for range in ["1-65536", "2-1", "0-1", "+1-2", "1-000001"] {
            assert!(!validate_for_edit(
                &mut json!({"worktree":{"servicePorts":{"range":range}}})
            ));
        }
        let mut raw = json!({"worktree":{"servicePorts":{"range":" 1-65535 "}},
            "metadataGeneration":{"title":{"instructions":false},"future":123}});
        assert!(validate_for_edit(&mut raw));
        assert_eq!(raw["worktree"]["servicePorts"]["range"], "1-65535");
        assert_eq!(raw["metadataGeneration"], json!({"title":{},"future":123}));
    }
}
