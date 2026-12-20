//! Daemon-wide provider installation reads, update operations and observers.
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use paseo_agent::{ClaudeCliLocator, parse_claude_code_version};
use paseo_core::bounded_command::run_bounded_capturing_output;
use paseo_core::workspace_provisioning::expand_tilde;
use paseo_protocol::{
    ProviderInstallation, ProviderInstallationInspection as Inspection,
    ProviderInstallationUpdate as Update, ProviderInstallationUpdateCheck as Check,
    ProviderInstallationUpdateClearedPayload as Cleared,
    ProviderInstallationUpdateOperation as Operation, ProviderInstallationUpdateOutput as Output,
    ProviderInstallationUpdateOutputType as OutputType,
    ProviderInstallationUpdateProgressPayload as Progress,
    ProviderInstallationUpdateSubscribeRequestPayload as SubscribeRequest,
    ProviderInstallationUpdateSubscribeResponsePayload as SubscribeResponse,
    SessionOutboundMessage, WSOutboundMessage, encode_ws_outbound,
};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinHandle;

use super::agent::AgentService;
use crate::router::{OutboundSender, SessionContext, iso8601_utc_now};

const SHORT_TTL: Duration = Duration::from_secs(30);
const CHECK_TTL: Duration = Duration::from_secs(3600);
const OUTPUT_LIMIT: usize = 65_536;
const UPDATED: &str = "Claude Code is updated. New agents use the new version; running agents keep theirs until restarted.";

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

#[derive(Default)]
struct ReadCaches {
    inspection: Mutex<Option<InspectionCache>>,
    check: Mutex<Option<CheckCache>>,
}

#[derive(Default)]
struct Registry {
    latest: HashMap<String, RetainedUpdate>,
    observers: HashMap<String, (String, OutboundSender)>,
    caches: Arc<ReadCaches>,
    stopping: bool,
}

struct RetainedUpdate {
    operation: Operation,
    output: VecDeque<Output>,
    units: usize,
    truncated: bool,
    task: JoinHandle<()>,
}

impl RetainedUpdate {
    fn snapshot(&self) -> Update {
        Update {
            operation: self.operation.clone(),
            output: self.output.iter().cloned().collect(),
            truncated: self.truncated.then_some(true),
        }
    }

    // JavaScript string lengths are UTF-16 code units. Publish only the kept part.
    fn append(&mut self, mut entry: Output) -> Output {
        let mut units = entry.text.encode_utf16().count();
        if units > OUTPUT_LIMIT {
            let utf16: Vec<_> = entry
                .text
                .encode_utf16()
                .skip(units - OUTPUT_LIMIT)
                .collect();
            entry.text = String::from_utf16_lossy(&utf16);
            units = OUTPUT_LIMIT;
            self.truncated = true;
        }
        self.units += units;
        self.output.push_back(entry.clone());
        while self.units > OUTPUT_LIMIT {
            let dropped = self.output.pop_front().expect("retained output");
            self.units -= dropped.text.encode_utf16().count();
            self.truncated = true;
        }
        entry
    }
}

impl Registry {
    fn observers(&self, provider: &str) -> Vec<(String, OutboundSender)> {
        self.observers
            .iter()
            .filter(|(_, (name, _))| name == provider)
            .map(|(id, (_, sender))| (id.clone(), sender.clone()))
            .collect()
    }
}

async fn publish(
    observers: Vec<(String, OutboundSender)>,
    message: impl Fn(String) -> SessionOutboundMessage,
) {
    futures_util::future::join_all(observers.into_iter().map(|(id, sender)| {
        let frame = WSOutboundMessage::Session {
            message: message(id),
        };
        let text = encode_ws_outbound(&frame).expect("protocol outbound values serialize");
        async move { sender.send_text(text).await }
    }))
    .await;
}

async fn progress(
    observers: Vec<(String, OutboundSender)>,
    provider: &str,
    operation: &Operation,
    output: Option<Output>,
) {
    publish(observers, |id| {
        SessionOutboundMessage::ProviderInstallationUpdateProgress {
            payload: Box::new(Progress {
                subscription_id: Some(id),
                provider: provider.to_owned(),
                operation: operation.clone(),
                output: output.iter().cloned().collect(),
            }),
        }
    })
    .await;
}

#[derive(Clone)]
pub(crate) struct ProviderInstallationService {
    registry: Arc<Mutex<Registry>>,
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
            registry: Arc::default(),
            fetch: Arc::new(fetch),
        }
    }

    pub(crate) async fn update(
        &self,
        agent: &AgentService,
        provider: &str,
    ) -> Result<Option<Update>, String> {
        if provider != "claude" {
            return Ok(None);
        }
        let mut registry = self.registry.lock().await;
        if registry.stopping {
            return Err("The daemon is stopping".into());
        }
        if let Some(update) = registry.latest.get(provider)
            && matches!(update.operation, Operation::Running { .. })
        {
            return Ok(Some(update.snapshot()));
        }

        let operation = Operation::Running {
            id: uuid::Uuid::new_v4().to_string(),
            started_at: iso8601_utc_now(),
        };
        // Capture the audience now. A later subscriber already sees the running snapshot.
        let observers = registry.observers(provider);
        let start = operation.clone();
        let service = self.clone();
        let agent = agent.clone();
        let name = provider.to_owned();
        let task = tokio::spawn(async move {
            progress(observers, &name, &start, None).await;
            let result = service.run_command(&agent, &name).await;
            agent.refresh_known_providers().await;
            service.settle(&name, result).await;
        });
        let update = RetainedUpdate {
            operation,
            output: VecDeque::new(),
            units: 0,
            truncated: false,
            task,
        };
        let snapshot = update.snapshot();
        registry.latest.insert(provider.to_owned(), update);
        Ok(Some(snapshot))
    }

    pub(crate) async fn shutdown(&self) {
        let updates = {
            let mut registry = self.registry.lock().await;
            registry.stopping = true;
            std::mem::take(&mut registry.latest)
        };
        for update in updates.into_values() {
            update.task.abort();
            let _ = update.task.await;
        }
    }

    pub(crate) async fn subscribe(&self, ctx: &SessionContext, request: SubscribeRequest) {
        let SubscribeRequest {
            provider,
            request_id,
        } = request;
        let ids = if ctx.owned_subscriptions() {
            ctx.begin_subscription(&request_id, None)
        } else {
            Err("Provider update observation requires owned subscriptions")
        };
        let mut response = SubscribeResponse {
            provider,
            request_id,
            subscription_id: None,
            update: None.into(),
            error: None.into(),
        };
        let ids = match ids {
            Ok(ids) => ids,
            Err(error) => {
                response.error = Some(error.to_owned()).into();
                ctx.send_session(
                    SessionOutboundMessage::ProviderInstallationUpdateSubscribeResponse {
                        payload: Box::new(response),
                    },
                )
                .await;
                return;
            }
        };

        // Hold the publication lock through enqueue so even the first delta follows the reply.
        let mut registry = self.registry.lock().await;
        response.subscription_id = Some(ids.response_id.clone());
        response.update = registry
            .latest
            .get(&response.provider)
            .map(RetainedUpdate::snapshot)
            .into();
        registry.observers.insert(
            ids.id.clone(),
            (
                response.provider.clone(),
                ctx.subscription_outbound(&ids.id),
            ),
        );

        let state = self.registry.clone();
        let id = ids.id.clone();
        let mut disconnect = ctx.disconnect_watch();
        let (stop, stopped) = oneshot::channel();
        let watcher = tokio::spawn(async move {
            tokio::select! {
                _ = disconnect.wait_for(|closed| *closed) => {}
                _ = stopped => {}
            }
            state.lock().await.observers.remove(&id);
        });
        let displaced = ctx.register_subscription(
            "provider-update",
            ids,
            Box::new(move || {
                Box::pin(async move {
                    let _ = stop.send(());
                    let _ = watcher.await;
                })
            }),
        );
        ctx.send_session(
            SessionOutboundMessage::ProviderInstallationUpdateSubscribeResponse {
                payload: Box::new(response),
            },
        )
        .await;
        drop(registry);
        for release in displaced {
            release().await;
        }
    }

    async fn read_caches(&self, provider: &str, refresh: bool) -> Arc<ReadCaches> {
        let mut registry = self.registry.lock().await;
        if refresh
            && let Some(update) = registry.latest.get(provider)
            && let Operation::Failed { id, .. } = &update.operation
        {
            let operation_id = id.clone();
            registry.latest.remove(provider);
            publish(registry.observers(provider), |id| {
                SessionOutboundMessage::ProviderInstallationUpdateCleared {
                    payload: Box::new(Cleared {
                        subscription_id: Some(id),
                        provider: provider.to_owned(),
                        operation_id: operation_id.clone(),
                    }),
                }
            })
            .await;
        }
        registry.caches.clone()
    }

    async fn report(&self, provider: &str, r#type: OutputType, text: String) {
        let mut registry = self.registry.lock().await;
        let observers = registry.observers(provider);
        if let Some(update) = registry.latest.get_mut(provider) {
            let kept = update.append(Output { r#type, text });
            progress(observers, provider, &update.operation, Some(kept)).await;
        }
    }

    async fn settle(&self, provider: &str, result: Result<(), String>) {
        let mut registry = self.registry.lock().await;
        if result.is_ok() {
            // An in-flight read can finish against its old cache without restoring stale data.
            registry.caches = Arc::default();
        }
        let observers = registry.observers(provider);
        let Some(update) = registry.latest.get_mut(provider) else {
            return;
        };
        let Operation::Running { id, started_at } = update.operation.clone() else {
            return;
        };
        let finished_at = iso8601_utc_now();
        update.operation = match result {
            Ok(()) => Operation::Succeeded {
                id,
                started_at,
                finished_at,
                message: Some(UPDATED.into()),
            },
            Err(message) => Operation::Failed {
                id,
                started_at,
                finished_at,
                message,
            },
        };
        progress(observers, provider, &update.operation, None).await;
    }

    async fn run_command(&self, agent: &AgentService, provider: &str) -> Result<(), String> {
        let (mut command, _) = agent.installation_launch().await?;
        let executable = ClaudeCliLocator::with_executable(&command.executable)
            .locate_with_env(&command.env)
            .map_err(|_| "Claude Code is not installed")?;
        command.args.push("update".into());
        let line = format!("{} {}", executable.display(), command.args.join(" "));
        self.report(provider, OutputType::Message, format!("Running {line}\n"))
            .await;
        let mut updater = tokio::process::Command::new(executable);
        paseo_core::bounded_command::configure_background_command(updater.as_std_mut());
        updater
            .args(command.args)
            .envs(paseo_agent::login_shell::child_env())
            .envs(command.env);
        super::process::strip_daemon_password(updater.as_std_mut());
        let mut child = updater
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| error.to_string())?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let (status, (), ()) = tokio::try_join!(
            child.wait(),
            self.read_stream(provider, OutputType::Stdout, stdout),
            self.read_stream(provider, OutputType::Stderr, stderr),
        )
        .map_err(|error| error.to_string())?;
        match status.code() {
            Some(0) => Ok(()),
            Some(code) => Err(format!("{line} exited with code {code}")),
            None => Err(format!("{line} stopped by {}", signal_name(status))),
        }
    }

    async fn read_stream(
        &self,
        provider: &str,
        kind: OutputType,
        mut stream: impl AsyncRead + Unpin,
    ) -> std::io::Result<()> {
        let mut buffer = vec![0; 16 * 1024];
        let mut pending = 0;
        loop {
            let n = stream.read(&mut buffer[pending..]).await?;
            let bytes = &buffer[..pending + n];
            // Preserve an incomplete UTF-8 character across reads, including on stderr.
            let mut end = bytes.len();
            if n != 0 {
                let mut rest = bytes;
                while let Err(error) = std::str::from_utf8(rest) {
                    rest = &rest[error.valid_up_to()..];
                    let Some(invalid) = error.error_len() else {
                        end -= rest.len();
                        break;
                    };
                    rest = &rest[invalid..];
                }
            }
            if end != 0 {
                self.report(
                    provider,
                    kind.clone(),
                    String::from_utf8_lossy(&bytes[..end]).into_owned(),
                )
                .await;
            }
            if n == 0 {
                return Ok(());
            }
            pending = bytes.len() - end;
            buffer.copy_within(end..end + pending, 0);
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
        // These probes describe the daemon PATH, independent of the configured wrapper.
        let path = paseo_agent::login_shell::var("PATH")
            .and_then(|v| v.into_string().ok())
            .unwrap_or_default();
        let shell = paseo_agent::login_shell::var("SHELL")
            .and_then(|v| v.into_string().ok())
            .unwrap_or_else(|| "/bin/sh".into());
        #[cfg(unix)]
        let lookup = {
            // Probe the known name even for overrides. Never interpolate the configured command.
            let (matches, which) = command_probe("/usr/bin/which", ["-a", "claude"]).await;
            let (_, typed) = command_probe(&shell, ["-lc", "type -a 'claude'"]).await;
            let name = Path::new(&shell)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&shell);
            let matches = if matches.is_empty() {
                "(none)".into()
            } else {
                matches.replace('\n', "\n    ")
            };
            format!("{matches}\n  which -a claude: {which}\n  {name} -lc type -a claude: {typed}")
        };
        #[cfg(not(unix))]
        let lookup = {
            let mut which = Command::new("/usr/bin/which");
            which
                .envs(paseo_agent::login_shell::child_env())
                .args(["-a", "claude"]);
            diagnostic_output(which).await
        };
        let mut report = format!(
            "Claude Code\n  Command source: {source}\n  Configured command: {configured}\n  Daemon PATH: {path}\n  Daemon shell: {shell}\n  PATH matches: {lookup}\n  Binary{}: {binary}",
            if config.command.is_some() {
                " (override)"
            } else {
                ""
            }
        );
        let locator = ClaudeCliLocator::with_executable(&command.executable);
        let Ok(executable) = locator.locate_with_env(&command.env) else {
            report.push_str("\n  Resolved path: not found\n  Version: unknown\n  Models: —\n  Status: Unavailable");
            return Ok(report);
        };
        let mut auth = Command::new(&executable);
        auth.args(&command.args)
            .args(["auth", "status"])
            .envs(paseo_agent::login_shell::child_env())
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
            let Some(resolved) = agent.resolved_provider(provider).await? else {
                return Ok(None);
            };
            let inspection = match resolved.program() {
                None => Inspection::NotInstalled,
                Some(program) => {
                    let path = paseo_agent::providers::locate_executable(
                        Path::new(program),
                        &resolved.env,
                    );
                    if let Ok(path) = path {
                        let version = paseo_agent::providers::probe_cli_version(
                            &path,
                            resolved.args(),
                            &resolved.env,
                        )
                        .await
                        .ok();
                        Inspection::Installed { version }
                    } else {
                        Inspection::NotInstalled
                    }
                }
            };
            return Ok(Some(ProviderInstallation {
                install_url: resolved.docs_url,
                update_url: None,
                can_update: Some(false),
                inspection: Some(inspection),
            }));
        }
        let (command, _) = agent.installation_launch().await?;
        let caches = self.read_caches(provider, refresh).await;
        let (inspection, _) = Self::read_inspection(&caches, command, refresh).await;
        Ok(Some(ProviderInstallation {
            install_url: Some("https://code.claude.com/docs/en/setup#install-claude-code".into()),
            update_url: Some("https://code.claude.com/docs/en/setup#update-claude-code".into()),
            can_update: Some(true),
            inspection: Some(inspection),
        }))
    }

    async fn read_inspection(
        caches: &ReadCaches,
        command: ClaudeCommand,
        refresh: bool,
    ) -> (Inspection, Option<PathBuf>) {
        let requested = Instant::now();
        let mut cache = caches.inspection.lock().await;
        if let Some(entry) = cache
            .as_ref()
            .filter(|entry| entry.fresh(&command, requested, refresh))
        {
            return entry.value.clone();
        }
        let locator = ClaudeCliLocator::with_executable(&command.executable);
        let path = locator.locate_with_env(&command.env).ok();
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
        let caches = self.read_caches(provider, refresh).await;
        let (inspection, path) = Self::read_inspection(&caches, command.clone(), refresh).await;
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
        let mut cache = caches.check.lock().await;
        let key = (command, version);
        if let Some(entry) = cache
            .as_ref()
            .filter(|entry| entry.fresh(&key, requested, refresh))
        {
            return Ok(Some(entry.value.clone()));
        }
        let fetch = self.fetch.clone();
        let dir = paseo_agent::login_shell::claude_config_dir(&key.0.env)
            .unwrap_or_else(|_| PathBuf::from(expand_tilde("~/.claude")));
        let executable = path.unwrap_or_else(|| key.0.executable.clone());
        let release =
            tokio::task::spawn_blocking(move || latest_release(&executable, &dir, &*fetch))
                .await
                .map_err(|error| error.to_string())?;
        let value = release_check(&key.1, release);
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

#[cfg(unix)]
fn signal_name(status: ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    // Node reports the symbolic name. BSD and Linux use different signal numbers.
    let signal = status.signal().unwrap_or_default();
    let names = if cfg!(any(
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    )) {
        "HUP INT QUIT ILL TRAP ABRT EMT FPE KILL BUS SEGV SYS PIPE ALRM TERM URG STOP TSTP CONT CHLD TTIN TTOU IO XCPU XFSZ VTALRM PROF WINCH INFO USR1 USR2"
    } else {
        "HUP INT QUIT ILL TRAP ABRT BUS FPE KILL USR1 SEGV USR2 PIPE ALRM TERM STKFLT CHLD CONT STOP TSTP TTIN TTOU URG XCPU XFSZ VTALRM PROF WINCH IO PWR SYS"
    };
    names
        .split_ascii_whitespace()
        .nth((signal - 1) as usize)
        .map(|name| format!("SIG{name}"))
        .unwrap_or_else(|| signal.to_string())
}

#[cfg(not(unix))]
fn signal_name(status: ExitStatus) -> String {
    status.to_string()
}

/// Return stdout separately so PATH matches can reuse the bounded which probe.
#[cfg(unix)]
async fn command_probe(program: &str, args: [&str; 2]) -> (String, String) {
    use std::os::unix::process::ExitStatusExt;

    async fn read(
        pipe: impl AsyncRead + Unpin,
        bytes: &mut Vec<u8>,
        stream: &str,
    ) -> Result<(), String> {
        const LIMIT: usize = 32 * 1024;
        pipe.take((LIMIT + 1) as u64)
            .read_to_end(bytes)
            .await
            .map_err(|e| e.to_string())?;
        if bytes.len() > LIMIT {
            bytes.truncate(LIMIT);
            return Err(format!(
                "{stream} maxBuffer length exceeded\nexit code: ERR_CHILD_PROCESS_STDIO_MAXBUFFER"
            ));
        }
        Ok(())
    }

    fn display(bytes: &[u8]) -> String {
        let text = String::from_utf8_lossy(bytes);
        let mut units = text.trim().encode_utf16();
        let mut value = String::from_utf16_lossy(&units.by_ref().take(4096).collect::<Vec<_>>());
        if units.next().is_some() {
            value.push_str("…(truncated)");
        }
        value
    }

    let mut command = tokio::process::Command::new(program);
    paseo_core::bounded_command::configure_background_command(command.as_std_mut());
    command.envs(paseo_agent::login_shell::child_env());
    super::process::strip_daemon_password(command.as_std_mut());
    let mut child = match command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            let code = match error.kind() {
                std::io::ErrorKind::NotFound => "ENOENT",
                std::io::ErrorKind::PermissionDenied => "EACCES",
                _ => return (String::new(), error.to_string()),
            };
            return (
                String::new(),
                format!("spawn {program} {code}\nexit code: {code}"),
            );
        }
    };
    let out = child.stdout.take().expect("piped stdout");
    let err = child.stderr.take().expect("piped stderr");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let result = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::try_join!(
            async { child.wait().await.map_err(|e| e.to_string()) },
            read(out, &mut stdout, "stdout"),
            read(err, &mut stderr, "stderr"),
        )
    })
    .await;
    let stdout = display(&stdout);
    let stderr = display(&stderr);
    let mut sections = Vec::new();
    let failure = match result {
        Ok(Ok((status, (), ()))) if status.success() => None,
        Ok(Err(message)) => Some(message),
        result => {
            let mut message = format!("Command failed: {program} {}", args.join(" "));
            if !stderr.is_empty() {
                message.push_str(&format!("\n{stderr}"));
            }
            match result {
                Ok(Ok((status, (), ()))) => {
                    if let Some(code) = status.code() {
                        message.push_str(&format!("\nexit code: {code}"));
                    } else if let Some(signal) = status.signal() {
                        message.push_str(&format!("\nsignal: {signal}"));
                    }
                }
                _ => message.push_str("\nsignal: SIGKILL"),
            }
            Some(message)
        }
    };
    if let Some(message) = failure {
        sections.push(message);
        if !stderr.is_empty() {
            sections.push(format!("stderr: {stderr}"));
        }
        if !stdout.is_empty() {
            sections.push(format!("stdout: {stdout}"));
        }
    } else {
        if !stdout.is_empty() {
            sections.push(stdout.clone());
        }
        if !stderr.is_empty() {
            sections.push(format!("stderr: {stderr}"));
        }
        if sections.is_empty() {
            sections.push("(no output)".into());
        }
    }
    (stdout, sections.join("\n"))
}

async fn diagnostic_output(mut command: Command) -> String {
    super::process::strip_daemon_password(&mut command);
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

fn release_check(installed: &str, release: Result<String, String>) -> Check {
    match release {
        Ok(latest) => compare_versions(installed, latest.trim()),
        Err(message) => Check::Error { message },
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
    fn release_failure_preserves_message_and_distinguishes_unknown_versions() {
        assert!(matches!(release_check("2.0.0", Err("offline".into())),
            Check::Error { message } if message == "offline"));
        for (installed, latest) in [("bad", "2.0.0"), ("2.0.0", "bad")] {
            assert!(matches!(
                release_check(installed, Ok(latest.into())),
                Check::Unknown { .. }
            ));
        }
    }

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
