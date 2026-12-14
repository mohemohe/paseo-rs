//! Claude's read-only diagnostic and installation operations. Keep one cache per
//! daemon and invalidate it when the provider launcher or reported version changes.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use paseo_agent::{ClaudeCliLocator, parse_claude_code_version};
use paseo_core::bounded_command::run_bounded_capturing_output;
use paseo_core::workspace_provisioning::expand_tilde;
use paseo_protocol::{
    ProviderInstallation, ProviderInstallationInspection as Inspection,
    ProviderInstallationUpdateCheck as Check,
};
use serde_json::Value;
use tokio::sync::Mutex;

use super::agent::AgentService;

const SHORT_TTL: Duration = Duration::from_secs(30);
const CHECK_TTL: Duration = Duration::from_secs(3600);

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ClaudeCommand {
    pub(crate) executable: PathBuf,
    pub(crate) args: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
}

struct Cached<K, V> {
    key: K,
    value: V,
    settled: Instant,
    ttl: Duration,
}

impl<K: PartialEq, V> Cached<K, V> {
    // A concurrent refresh can reuse a probe which settled while waiting for the lock.
    fn fresh(&self, key: &K, requested: Instant, refresh: bool) -> bool {
        &self.key == key
            && (self.settled >= requested || (!refresh && self.settled.elapsed() < self.ttl))
    }
}

type ReleaseFetcher = dyn Fn(&str) -> Result<String, String> + Send + Sync;
type InspectionCache = Cached<ClaudeCommand, (Inspection, Option<PathBuf>)>;
type CheckCache = Cached<(ClaudeCommand, String), Check>;

pub(crate) struct ProviderInstallationService {
    inspection: Mutex<Option<InspectionCache>>,
    check: Mutex<Option<CheckCache>>,
    fetch: Arc<ReleaseFetcher>,
}

impl Default for ProviderInstallationService {
    fn default() -> Self {
        Self::with_fetcher(fetch_release)
    }
}

impl ProviderInstallationService {
    pub(crate) fn with_fetcher(
        fetch: impl Fn(&str) -> Result<String, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            inspection: Mutex::default(),
            check: Mutex::default(),
            fetch: Arc::new(fetch),
        }
    }

    pub(crate) async fn diagnostic(
        &self,
        agent: &AgentService,
        provider: &str,
    ) -> Result<String, String> {
        if provider != "claude" {
            return Ok(format!(
                "{provider}\n  Error: Provider {provider} is not configured"
            ));
        }
        let (command, config) = agent.installation_launch().await?;
        let source = if config.command.is_some() {
            "override"
        } else {
            "default"
        };
        let binary = command.executable.display();
        let configured = std::iter::once(binary.to_string())
            .chain(command.args.iter().cloned())
            .collect::<Vec<_>>()
            .join(" ");
        let path = std::env::var("PATH").unwrap_or_default();
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let mut which = Command::new("/usr/bin/which");
        which.args(["-a", "claude"]);
        let matches = diagnostic_output(which).await;
        let mut report = format!(
            "Claude Code\n  Command source: {source}\n  Configured command: {configured}\n  Daemon PATH: {path}\n  Daemon shell: {shell}\n  PATH matches: {matches}\n  Binary{}: {binary}",
            if config.command.is_some() {
                " (override)"
            } else {
                ""
            }
        );
        let locator = ClaudeCliLocator::with_executable(&command.executable);
        let Ok(executable) = locator.locate() else {
            report.push_str("\n  Resolved path: not found\n  Version: unknown\n  Models: —\n  Status: Unavailable");
            return Ok(report);
        };
        let mut auth = Command::new(&executable);
        auth.args(&command.args)
            .args(["auth", "status"])
            .envs(&command.env);
        let (probe, auth) = tokio::join!(
            locator.probe_version_with(&command.args, &command.env),
            diagnostic_output(auth)
        );
        let (version, status) = match probe {
            Ok(probe) => {
                let output = if probe.version_output.is_empty() {
                    probe.stderr_tail
                } else {
                    probe.version_output
                };
                let status = if config.enabled == Some(false) {
                    "Models: —\n  Status: Unavailable".to_owned()
                } else {
                    let count = agent
                        .diagnostic_model_count(&executable, &config, probe.version.as_deref())
                        .await;
                    format!("Models: {count}\n  Status: Ready")
                };
                (
                    if output.trim().is_empty() {
                        "unknown".into()
                    } else {
                        output.trim().to_owned()
                    },
                    status,
                )
            }
            Err(error) => (
                format!("error: {error}"),
                format!("Models: —\n  Status: Error: {error}"),
            ),
        };
        report.push_str(&format!(
            "\n  Resolved path: {}\n  Version: {version}\n  Auth: {auth}\n  {status}",
            executable.display()
        ));
        Ok(report)
    }

    pub(crate) async fn inspect(
        &self,
        agent: &AgentService,
        provider: &str,
        refresh: bool,
    ) -> Result<Option<ProviderInstallation>, String> {
        if provider != "claude" {
            return Ok(None);
        }
        let (command, _) = agent.installation_launch().await?;
        let (inspection, _) = self.read_inspection(command, refresh).await;
        Ok(Some(ProviderInstallation {
            install_url: Some("https://code.claude.com/docs/en/setup#install-claude-code".into()),
            update_url: Some("https://code.claude.com/docs/en/setup#update-claude-code".into()),
            can_update: Some(true),
            inspection: Some(inspection),
        }))
    }

    async fn read_inspection(
        &self,
        command: ClaudeCommand,
        refresh: bool,
    ) -> (Inspection, Option<PathBuf>) {
        let requested = Instant::now();
        let mut cache = self.inspection.lock().await;
        if let Some(entry) = cache
            .as_ref()
            .filter(|entry| entry.fresh(&command, requested, refresh))
        {
            return entry.value.clone();
        }
        let locator = ClaudeCliLocator::with_executable(&command.executable);
        let path = locator.locate().ok();
        let inspection = if path.is_some() {
            match locator
                .probe_version_with(&command.args, &command.env)
                .await
            {
                Ok(probe) => Inspection::Installed {
                    version: probe.version,
                },
                Err(error) => Inspection::Error {
                    message: error.to_string(),
                },
            }
        } else {
            Inspection::NotInstalled
        };
        let value = (inspection, path);
        *cache = Some(Cached {
            key: command,
            value: value.clone(),
            settled: Instant::now(),
            ttl: SHORT_TTL,
        });
        value
    }

    pub(crate) async fn check_updates(
        &self,
        agent: &AgentService,
        provider: &str,
        refresh: bool,
    ) -> Result<Option<Check>, String> {
        if provider != "claude" {
            return Ok(None);
        }
        let (command, _) = agent.installation_launch().await?;
        let (inspection, path) = self.read_inspection(command.clone(), refresh).await;
        let version = match inspection {
            Inspection::NotInstalled => return Ok(Some(unknown("Not installed"))),
            Inspection::Error { message } => return Ok(Some(Check::Error { message })),
            Inspection::Installed { version: None } => {
                return Ok(Some(unknown(
                    "The configured command does not report its version",
                )));
            }
            Inspection::Installed {
                version: Some(version),
            } => version,
        };
        let requested = Instant::now();
        let mut cache = self.check.lock().await;
        let key = (command, version);
        if let Some(entry) = cache
            .as_ref()
            .filter(|entry| entry.fresh(&key, requested, refresh))
        {
            return Ok(Some(entry.value.clone()));
        }
        let fetch = self.fetch.clone();
        let dir = key
            .0
            .env
            .get("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(expand_tilde("~/.claude")));
        let executable = path.unwrap_or_else(|| key.0.executable.clone());
        let release =
            tokio::task::spawn_blocking(move || latest_release(&executable, &dir, &*fetch))
                .await
                .map_err(|error| error.to_string())?;
        let value = match release {
            Ok(latest) => compare_versions(&key.1, latest.trim()),
            Err(message) => unknown(message),
        };
        let ttl = if matches!(value, Check::Current | Check::Available { .. }) {
            CHECK_TTL
        } else {
            SHORT_TTL
        };
        *cache = Some(Cached {
            key,
            value: value.clone(),
            settled: Instant::now(),
            ttl,
        });
        Ok(Some(value))
    }
}

async fn diagnostic_output(mut command: Command) -> String {
    match tokio::task::spawn_blocking(move || {
        run_bounded_capturing_output(&mut command, None, Duration::from_secs(5))
    })
    .await
    {
        Ok(Ok(output)) => {
            let text = [output.stdout, output.stderr]
                .iter()
                .map(|bytes| {
                    String::from_utf8_lossy(bytes)
                        .trim()
                        .replace('\n', "\n    ")
                })
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join("\n    ");
            if text.is_empty() {
                "(none)".into()
            } else {
                text
            }
        }
        Ok(Err(error)) => format!("error: {error}"),
        Err(error) => format!("error: {error}"),
    }
}

fn fetch_release(url: &str) -> Result<String, String> {
    let output = run_bounded_capturing_output(
        Command::new("curl").args(["-fsSL", "--max-time", "20", url]),
        None,
        Duration::from_secs(21),
    )
    .map_err(|error| format!("curl: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "curl {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|error| error.to_string())
}

fn latest_release(
    executable: &Path,
    config: &Path,
    fetch: &ReleaseFetcher,
) -> Result<String, String> {
    let path = executable
        .canonicalize()
        .unwrap_or_else(|_| executable.to_owned());
    if let Some((_, rest)) = path.to_string_lossy().split_once("/Caskroom/")
        && let Some((cask, _)) = rest.split_once('/')
    {
        let cask = cask
            .bytes()
            .map(|byte| {
                if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                    char::from(byte).to_string()
                } else {
                    format!("%{byte:02X}")
                }
            })
            .collect::<String>();
        let url = format!("https://formulae.brew.sh/api/cask/{cask}.json");
        let data: Value = serde_json::from_str(&fetch(&url)?).map_err(|error| error.to_string())?;
        return data["version"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("{url} has no version"));
    }
    let settings = std::fs::read(config.join("settings.json"))
        .ok()
        .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
        .unwrap_or_default();
    let channel = settings["autoUpdatesChannel"]
        .as_str()
        .filter(|channel| matches!(*channel, "latest" | "stable" | "rc"))
        .unwrap_or("latest");
    fetch(&format!(
        "https://downloads.claude.ai/claude-code-releases/{channel}"
    ))
}

fn unknown(message: impl Into<String>) -> Check {
    Check::Unknown {
        message: Some(message.into()),
    }
}

fn compare_versions(installed: &str, latest: &str) -> Check {
    let Some(current) = parse_claude_code_version(installed) else {
        return unknown("The installed version is not readable");
    };
    let Some(release) = parse_claude_code_version(latest) else {
        return unknown(format!("Unrecognized release {latest}"));
    };
    if release > current {
        Check::Available {
            versions: Some(vec![latest.into()]),
            message: None,
        }
    } else {
        Check::Current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_coalesces_in_flight_reads_and_expires_by_outcome() {
        let now = Instant::now();
        let mut entry = Cached {
            key: "2.0.0",
            value: (),
            settled: now - Duration::from_secs(60),
            ttl: SHORT_TTL,
        };
        assert!(!entry.fresh(&"2.0.0", now, false));
        entry.ttl = CHECK_TTL;
        assert!(entry.fresh(&"2.0.0", now, false));
        assert!(!entry.fresh(&"2.0.0", now, true));
        assert!(!entry.fresh(&"2.1.0", now, false));
        assert!(entry.fresh(&"2.0.0", now - Duration::from_secs(61), true));
    }

    #[test]
    fn only_use_known_channels_and_default_on_invalid_settings() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        for (settings, channel) in [
            (r#"{"autoUpdatesChannel":"rc"}"#, "rc"),
            (r#"{"autoUpdatesChannel":"other"}"#, "latest"),
            ("{", "latest"),
        ] {
            std::fs::write(dir.join("settings.json"), settings).unwrap();
            let url = latest_release(&dir.join("claude"), dir, &|url| Ok(url.to_owned())).unwrap();
            assert_eq!(
                url,
                format!("https://downloads.claude.ai/claude-code-releases/{channel}")
            );
        }
    }
}
