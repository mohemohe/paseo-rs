//! Hooks that let coding agents report their activity from a Paseo terminal (upstream
//! `terminal/agent-hooks`): which events mean what, and installing them in the agents' own
//! configuration files.
//!
//! The commands and their markers match upstream, so an upstream installation sharing the same
//! home recognizes, updates and removes them.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::private_files::write_private_file_atomic;

const CLAUDE_EVENTS: &[&str] = &[
    "UserPromptSubmit",
    "Stop",
    "StopFailure",
    "SessionEnd",
    "Notification",
    "PostToolUse",
];
const CODEX_EVENTS: &[&str] = &[
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "Stop",
];

/// The state one hook event reports to the daemon: `running`, `idle` or `needs-input`.
/// `payload` reads what the agent wrote to the hook's stdin; only some events need it.
pub fn resolve_activity(
    provider: &str,
    event: &str,
    payload: impl FnOnce() -> Option<String>,
) -> Option<&'static str> {
    match (provider.to_lowercase().as_str(), event) {
        ("claude", "UserPromptSubmit" | "PostToolUse") => Some("running"),
        ("claude", "Stop" | "StopFailure" | "SessionEnd") => Some("idle"),
        ("claude", "Notification") => {
            let notification: Value = serde_json::from_str(&payload()?).ok()?;
            matches!(
                notification["notification_type"].as_str(),
                Some("idle_prompt" | "permission_prompt")
            )
            .then_some("needs-input")
        }
        ("codex", "UserPromptSubmit" | "PreToolUse" | "PostToolUse") => Some("running"),
        ("codex", "PermissionRequest") => Some("needs-input"),
        ("codex", "Stop") => Some("idle"),
        ("opencode", "session.status.busy" | "session.status.retry" | "permission.replied") => {
            Some("running")
        }
        ("opencode", "session.status.idle") => Some("idle"),
        ("opencode", "permission.asked") => Some("needs-input"),
        _ => None,
    }
}

/// The agent configuration files the hooks are installed in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentHookFiles {
    pub claude: PathBuf,
    pub codex: PathBuf,
    pub opencode: PathBuf,
}

impl AgentHookFiles {
    /// The files of the user running this process.
    pub fn of_user() -> Option<Self> {
        let home = std::env::home_dir()?;
        Some(Self::resolve(&home, |name| {
            std::env::var_os(name).map(PathBuf::from)
        }))
    }

    pub fn resolve(home: &Path, env: impl Fn(&str) -> Option<PathBuf>) -> Self {
        let configured = |name: &str| env(name).filter(|path| !path.as_os_str().is_empty());
        let opencode = configured("OPENCODE_CONFIG_DIR").unwrap_or_else(|| {
            configured("XDG_CONFIG_HOME")
                .unwrap_or_else(|| home.join(".config"))
                .join("opencode")
        });
        Self {
            claude: configured("CLAUDE_CONFIG_DIR")
                .unwrap_or_else(|| home.join(".claude"))
                .join("settings.json"),
            codex: configured("CODEX_HOME")
                .unwrap_or_else(|| home.join(".codex"))
                .join("hooks.json"),
            opencode: opencode.join("plugins/paseo-terminal-activity.js"),
        }
    }

    /// Adds the hooks, keeping everything else in the files. Returns what failed, per agent.
    pub fn install(&self) -> Vec<(&'static str, io::Error)> {
        failures([
            ("claude", update(&self.claude, &CLAUDE, true)),
            ("codex", update(&self.codex, &CODEX, true)),
            ("opencode", self.install_plugin()),
        ])
    }

    /// Removes the hooks, and only them.
    pub fn uninstall(&self) -> Vec<(&'static str, io::Error)> {
        let plugin = match std::fs::remove_file(&self.opencode) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
        failures([
            ("claude", update(&self.claude, &CLAUDE, false)),
            ("codex", update(&self.codex, &CODEX, false)),
            ("opencode", plugin),
        ])
    }

    fn install_plugin(&self) -> io::Result<()> {
        if read(&self.opencode)?.as_deref() == Some(OPENCODE_PLUGIN) {
            return Ok(());
        }
        write_private_file_atomic(&self.opencode, OPENCODE_PLUGIN)
    }
}

fn failures(results: [(&'static str, io::Result<()>); 3]) -> Vec<(&'static str, io::Error)> {
    results
        .into_iter()
        .filter_map(|(agent, result)| Some((agent, result.err()?)))
        .collect()
}

struct Hooks {
    provider: &'static str,
    events: &'static [&'static str],
    /// Part of every command installed here.
    marker: &'static str,
    /// Codex takes a separate command for Windows.
    windows: bool,
}

const CLAUDE: Hooks = Hooks {
    provider: "claude",
    events: CLAUDE_EVENTS,
    marker: "hooks claude",
    windows: false,
};
const CODEX: Hooks = Hooks {
    provider: "codex",
    events: CODEX_EVENTS,
    marker: "hooks codex",
    windows: true,
};

impl Hooks {
    fn entry(&self, event: &str) -> Value {
        let arguments = format!("hooks {} {event}", self.provider);
        let mut hook = json!({
            "type": "command",
            "command": format!(
                "if [ -n \"$PASEO_TERMINAL_ID\" ]; then \"${{PASEO_HOOK_CLI:-paseo}}\" {arguments}; fi"
            ),
        });
        if self.windows {
            hook["commandWindows"] = json!(format!(
                "if defined PASEO_TERMINAL_ID (if defined PASEO_HOOK_CLI (\"%PASEO_HOOK_CLI%\" {arguments}) else (paseo {arguments})) else (exit /b 0)"
            ));
        }
        hook["timeout"] = json!(10);
        json!({"matcher": "", "hooks": [hook]})
    }

    fn is_ours(&self, hook: &Value) -> bool {
        ["command", "commandWindows", "command_windows"]
            .iter()
            .any(|key| {
                hook[key]
                    .as_str()
                    .is_some_and(|command| command.contains(self.marker))
            })
    }

    /// The event's entries without the hooks installed here.
    fn user_entries(&self, entries: Option<&Value>) -> Vec<Value> {
        entries
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|entry| entry.is_object())
            .filter_map(|entry| {
                let hooks: Vec<_> = entry["hooks"]
                    .as_array()?
                    .iter()
                    .filter(|hook| hook.is_object() && !self.is_ours(hook))
                    .cloned()
                    .collect();
                if hooks.is_empty() {
                    return None;
                }
                let mut entry = entry.clone();
                entry["hooks"] = Value::Array(hooks);
                Some(entry)
            })
            .collect()
    }

    fn apply(&self, config: &mut Map<String, Value>, install: bool) {
        if !config.get("hooks").is_some_and(Value::is_object) {
            if !install {
                return;
            }
            config.insert("hooks".into(), json!({}));
        }
        let Some(hooks) = config.get_mut("hooks").and_then(Value::as_object_mut) else {
            return;
        };
        for event in self.events {
            if !install && !hooks.contains_key(*event) {
                continue;
            }
            let mut entries = self.user_entries(hooks.get(*event));
            if install {
                entries.push(self.entry(event));
            }
            if entries.is_empty() {
                hooks.shift_remove(*event);
            } else {
                hooks.insert((*event).to_owned(), Value::Array(entries));
            }
        }
    }
}

fn read(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// A file that is not a JSON object is left alone.
fn update(path: &Path, hooks: &Hooks, install: bool) -> io::Result<()> {
    let current: Option<Map<String, Value>> = match read(path)? {
        Some(text) => Some(serde_json::from_str(&text)?),
        None if !install => return Ok(()),
        None => None,
    };
    let mut next = current.clone().unwrap_or_default();
    hooks.apply(&mut next, install);
    if current.as_ref() == Some(&next) {
        return Ok(());
    }
    write_private_file_atomic(path, serde_json::to_string_pretty(&next)? + "\n")
}

/// Upstream `OPENCODE_PLUGIN_SOURCE`, except that it runs the CLI of the terminal it is in:
/// this app's command is not called `paseo`. OpenCode 1 calls `server()`, OpenCode 2 `setup()`.
const OPENCODE_PLUGIN: &str = r#"const V1_STATUS_EVENTS = {
  busy: "session.status.busy",
  retry: "session.status.retry",
  idle: "session.status.idle",
};

const V2_EVENTS = {
  "session.execution.started": "session.status.busy",
  "session.execution.succeeded": "session.status.idle",
  "session.execution.failed": "session.status.idle",
  "session.execution.interrupted": "session.status.idle",
  "permission.asked": "permission.asked",
  "permission.replied": "permission.replied",
};

function paseoEventForV1(event) {
  const type = event.type;
  if (type === "permission.asked") return "permission.asked";
  if (type === "permission.replied") return "permission.replied";
  if (type !== "session.status") return null;
  return V1_STATUS_EVENTS[event.properties.status.type] ?? null;
}

let pendingHook = Promise.resolve();

function runPaseoHook(event) {
  if (!process.env.PASEO_TERMINAL_ID) return;
  pendingHook = pendingHook.then(async () => {
    try {
      const child = Bun.spawn([process.env.PASEO_HOOK_CLI || "paseo", "hooks", "opencode", event], {
        stdin: "ignore",
        stdout: "ignore",
        stderr: "ignore",
      });
      await child.exited;
    } catch {}
  });
  return pendingHook;
}

export default {
  id: "paseo-terminal-activity",
  server() {
    return {
      event: async ({ event }) => {
        const paseoEvent = paseoEventForV1(event);
        if (paseoEvent) await runPaseoHook(paseoEvent);
      },
    };
  },
  setup(ctx) {
    const controller = new AbortController();
    void (async () => {
      for await (const event of ctx.event.subscribe({ signal: controller.signal })) {
        const paseoEvent = V2_EVENTS[event.type];
        if (paseoEvent) await runPaseoHook(paseoEvent);
      }
    })().catch(() => {});
    return () => controller.abort();
  },
};
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn events_report_the_state_upstream_reports() {
        let state = |provider: &str, event: &str, payload: Option<&str>| {
            resolve_activity(provider, event, || payload.map(str::to_owned))
        };
        assert_eq!(state("Claude", "PostToolUse", None), Some("running"));
        assert_eq!(state("claude", "Stop", None), Some("idle"));
        assert_eq!(
            state(
                "claude",
                "Notification",
                Some(r#"{"notification_type":"permission_prompt"}"#)
            ),
            Some("needs-input")
        );
        assert_eq!(
            state(
                "claude",
                "Notification",
                Some(r#"{"notification_type":"auth_success"}"#)
            ),
            None
        );
        assert_eq!(state("claude", "Notification", None), None);
        assert_eq!(
            state("codex", "PermissionRequest", None),
            Some("needs-input")
        );
        assert_eq!(state("opencode", "session.status.idle", None), Some("idle"));
        assert_eq!(state("other", "Stop", None), None);
    }

    #[test]
    fn hooks_are_added_to_the_users_configuration_and_removed_again() {
        let home = tempfile::tempdir().unwrap();
        let files = AgentHookFiles::resolve(home.path(), |_| None);
        let original = json!({
            "model": "opus",
            "hooks": {
                "Stop": [{"matcher": "", "hooks": [{"type": "command", "command": "say done"}]}],
                "PreCompact": [{"hooks": [{"type": "command", "command": "true"}]}],
            },
            "theme": "dark",
        });
        fs::create_dir_all(files.claude.parent().unwrap()).unwrap();
        fs::write(&files.claude, original.to_string()).unwrap();

        assert!(files.install().is_empty());
        let installed = fs::read_to_string(&files.claude).unwrap();
        let config: Value = serde_json::from_str(&installed).unwrap();
        assert_eq!(
            config.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["model", "hooks", "theme"]
        );
        let stop = config["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert_eq!(stop[0]["hooks"][0]["command"], "say done");
        assert_eq!(
            stop[1]["hooks"][0]["command"],
            r#"if [ -n "$PASEO_TERMINAL_ID" ]; then "${PASEO_HOOK_CLI:-paseo}" hooks claude Stop; fi"#
        );
        let codex: Value =
            serde_json::from_str(&fs::read_to_string(&files.codex).unwrap()).unwrap();
        assert!(
            codex["hooks"]["PermissionRequest"][0]["hooks"][0]["commandWindows"]
                .as_str()
                .unwrap()
                .contains("hooks codex PermissionRequest")
        );
        assert!(files.opencode.is_file());

        // Installing again changes nothing.
        assert!(files.install().is_empty());
        assert_eq!(fs::read_to_string(&files.claude).unwrap(), installed);

        assert!(files.uninstall().is_empty());
        let config: Value =
            serde_json::from_str(&fs::read_to_string(&files.claude).unwrap()).unwrap();
        assert_eq!(config, original);
        assert!(!files.opencode.exists());
    }

    #[test]
    fn an_unreadable_configuration_is_left_alone() {
        let home = tempfile::tempdir().unwrap();
        let files = AgentHookFiles::resolve(home.path(), |name| {
            (name == "CLAUDE_CONFIG_DIR").then(|| home.path().join("claude"))
        });
        assert_eq!(files.claude, home.path().join("claude/settings.json"));
        fs::create_dir_all(home.path().join("claude")).unwrap();
        fs::write(&files.claude, "{ // comment\n}").unwrap();
        let failed = files.install();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0, "claude");
        assert_eq!(
            fs::read_to_string(&files.claude).unwrap(),
            "{ // comment\n}"
        );
        // Removing hooks that were never installed creates no files.
        fs::remove_file(&files.codex).unwrap();
        files.uninstall();
        assert!(!files.codex.exists());
    }
}
