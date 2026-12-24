//! Daemon-wide provider installation reads, update operations and observers.
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use paseo_agent::ClaudeCliLocator;
use paseo_agent::providers::{ProviderKind, locate_executable};
use paseo_core::bounded_command::run_bounded_capturing_output;
use paseo_core::workspace_provisioning::expand_tilde;
use paseo_plugin_runtime::PluginProviderInstallationMetadata;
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
use regex::Regex;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;

use super::agent::AgentService;
use super::plugin::{InstallationCall, PluginService};
use crate::router::{OutboundSender, SessionContext, iso8601_utc_now};

const SHORT_TTL: Duration = Duration::from_secs(30);
const CHECK_TTL: Duration = Duration::from_secs(3600);
const OUTPUT_LIMIT: usize = 65_536;
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const OMP_CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const PLUGIN_INSPECT_TIMEOUT: Duration = Duration::from_secs(20);
const PLUGIN_CHECK_TIMEOUT: Duration = Duration::from_secs(25);
/// An update runs until it is done. The supervisor wants a deadline, so this one is a year.
const NO_TIMEOUT: Duration = Duration::from_secs(365 * 24 * 60 * 60);
const CODEX_RELEASE_API: &str = "https://api.github.com/repos/openai/codex/releases/latest";
const CODEX_RELEASE_PAGE: &str = "https://github.com/openai/codex/releases/latest";
const PI_RELEASE_API: &str = "https://pi.dev/api/latest-version";

/// How a provider's CLI is installed and updated, from upstream's provider definitions.
struct CliDef {
    name: &'static str,
    install_url: &'static str,
    update_url: Option<&'static str>,
    /// What `--version` prints before the version.
    version_prefix: &'static str,
    /// The CLI's own update command.
    update: &'static [&'static str],
    /// Whether the source that the CLI's updater asks is known.
    checks: bool,
}

impl CliDef {
    /// `None` for providers whose CLI cannot update itself.
    fn of(kind: ProviderKind) -> Option<Self> {
        const CODEX: &str = "https://developers.openai.com/codex/cli";
        const OMP: &str = "https://github.com/can1357/oh-my-pi#install";
        const PI: &str = "https://pi.dev/docs/latest/quickstart";
        Some(match kind {
            ProviderKind::Claude => Self {
                name: "Claude Code",
                install_url: "https://code.claude.com/docs/en/setup#install-claude-code",
                update_url: Some("https://code.claude.com/docs/en/setup#update-claude-code"),
                version_prefix: "",
                update: &["update"],
                checks: true,
            },
            ProviderKind::Codex => Self {
                name: "Codex",
                install_url: CODEX,
                update_url: Some(CODEX),
                version_prefix: "codex-cli ",
                update: &["update"],
                checks: true,
            },
            ProviderKind::Copilot => Self {
                name: "Copilot",
                install_url: "https://docs.github.com/en/copilot/how-tos/copilot-cli/set-up-copilot-cli/install-copilot-cli",
                update_url: Some(
                    "https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference",
                ),
                version_prefix: "GitHub Copilot CLI ",
                update: &["update"],
                checks: false,
            },
            ProviderKind::OpenCode => Self {
                name: "OpenCode",
                install_url: "https://opencode.ai/docs/",
                update_url: None,
                version_prefix: "opencode ",
                update: &["upgrade"],
                checks: false,
            },
            ProviderKind::Pi => Self {
                name: "Pi",
                install_url: PI,
                update_url: Some(PI),
                version_prefix: "",
                // `--self` leaves installed Pi packages alone.
                update: &["update", "--self"],
                checks: true,
            },
            ProviderKind::Omp => Self {
                name: "Oh My Pi",
                install_url: OMP,
                update_url: Some(OMP),
                version_prefix: "omp/",
                update: &["update"],
                checks: true,
            },
            ProviderKind::Antigravity
            | ProviderKind::Muse
            | ProviderKind::GenericAcp
            | ProviderKind::Plugin => {
                return None;
            }
        })
    }

    /// The version in the first line of the `--version` output.
    fn version_label(&self, output: &str) -> Option<String> {
        let line = output.lines().next()?.trim();
        let prefix = self.version_prefix;
        let version = match line.get(..prefix.len()) {
            Some(start) if start.eq_ignore_ascii_case(prefix) => &line[prefix.len()..],
            _ => line,
        };
        let version = version.trim().trim_end_matches('.');
        (!version.is_empty()).then(|| version.to_owned())
    }

    // Upstream asks for a daemon restart after an OpenCode update because its agents share one
    // server. Here every OpenCode agent starts its own.
    fn updated(&self) -> String {
        format!(
            "{} is updated. New agents use the new version; running agents keep theirs until restarted.",
            self.name
        )
    }
}

/// A provider's CLI as configured, without the arguments Paseo adds to run agents.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ProviderCommand {
    pub(crate) kind: ProviderKind,
    pub(crate) executable: PathBuf,
    pub(crate) args: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
}

impl ProviderCommand {
    fn locate(&self) -> Option<PathBuf> {
        if self.kind == ProviderKind::Claude {
            ClaudeCliLocator::with_executable(&self.executable)
                .locate_with_env(&self.env)
                .ok()
        } else {
            locate_executable(&self.executable, &self.env).ok()
        }
    }

    /// The located CLI with `args` after the configured ones, and its line for messages.
    fn subcommand(&self, executable: &Path, args: &[&str]) -> (tokio::process::Command, String) {
        let mut line = executable.display().to_string();
        for arg in self
            .args
            .iter()
            .map(String::as_str)
            .chain(args.iter().copied())
        {
            line.push(' ');
            line.push_str(arg);
        }
        let mut command = tokio::process::Command::new(executable);
        paseo_core::bounded_command::configure_background_command(command.as_std_mut());
        command
            .args(&self.args)
            .args(args)
            .envs(paseo_agent::login_shell::child_env())
            .envs(&self.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        super::process::strip_daemon_password(command.as_std_mut());
        (command, line)
    }

    /// Standard output and error of a subcommand that succeeds before the deadline.
    async fn read(
        &self,
        executable: &Path,
        args: &[&str],
        deadline: Duration,
    ) -> Result<(String, String), String> {
        let (mut command, line) = self.subcommand(executable, args);
        let output = tokio::time::timeout(deadline, command.output())
            .await
            .map_err(|_| format!("{line} timed out"))?
            .map_err(|error| format!("{line}: {error}"))?;
        let text = |bytes: &[u8]| {
            paseo_agent::strip_ansi(&String::from_utf8_lossy(bytes))
                .trim()
                .to_owned()
        };
        let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
        if output.status.success() {
            return Ok((stdout, stderr));
        }
        let mut message = exit_message(&line, output.status);
        if !stderr.is_empty() {
            message.push_str(&format!(": {stderr}"));
        }
        Err(message)
    }
}

fn exit_message(line: &str, status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("{line} exited with code {code}"),
        None => format!("{line} stopped by {}", signal_name(status)),
    }
}

/// `None` when the provider declares no command, and an error when it is not set up to launch.
type PluginLaunch = Result<Option<Value>, String>;

/// The installation of a provider that a plugin contributes. The plugin answers for it.
pub(crate) struct PluginInstallation {
    pub(crate) service: Arc<PluginService>,
    pub(crate) plugin_id: String,
    pub(crate) provider_id: String,
    pub(crate) metadata: PluginProviderInstallationMetadata,
    /// The command it runs, and whether that was found.
    pub(crate) launch: PluginLaunch,
}

impl PluginInstallation {
    fn updates(&self) -> bool {
        self.metadata.has_update == Some(true)
    }

    async fn call(
        &self,
        call: InstallationCall,
        installed: Option<&str>,
        timeout: Duration,
        reports: Option<mpsc::UnboundedSender<Value>>,
    ) -> Result<Value, String> {
        let mut request = json!({});
        if let Some(launch) = self.launch.as_ref().map_err(Clone::clone)? {
            request["launch"] = launch.clone();
        }
        if let Some(version) = installed {
            request["installedVersion"] = json!(version);
        }
        let (plugin, provider) = (&self.plugin_id, &self.provider_id);
        self.service
            .provider_installation(plugin, provider, call, request, timeout, reports)
            .await
    }

    async fn inspect(&self, caches: &ReadCaches, refresh: bool) -> Option<Inspection> {
        if !self.metadata.has_inspect {
            return None;
        }
        let requested = Instant::now();
        let mut cache = caches.plugin_inspection.lock().await;
        if let Some(entry) = cache
            .as_ref()
            .filter(|entry| entry.fresh(&self.launch, requested, refresh))
        {
            return Some(entry.value.clone());
        }
        let answer = self
            .call(
                InstallationCall::Inspect,
                None,
                PLUGIN_INSPECT_TIMEOUT,
                None,
            )
            .await;
        let value = parsed(answer).unwrap_or_else(|message| Inspection::Error { message });
        *cache = Some(Cached {
            key: self.launch.clone(),
            value: value.clone(),
            settled: Instant::now(),
            ttl: SHORT_TTL,
        });
        Some(value)
    }

    async fn check(&self, caches: &ReadCaches, refresh: bool) -> Check {
        let version = match self.inspect(caches, refresh).await {
            Some(Inspection::NotInstalled) => return unknown("Not installed"),
            Some(Inspection::Error { message }) => return Check::Error { message },
            Some(Inspection::Installed { version }) => version,
            None => None,
        };
        let requested = Instant::now();
        let mut cache = caches.plugin_check.lock().await;
        let key = (self.launch.clone(), version);
        if let Some(entry) = cache
            .as_ref()
            .filter(|entry| entry.fresh(&key, requested, refresh))
        {
            return entry.value.clone();
        }
        let call = InstallationCall::CheckUpdates;
        let answer = self
            .call(call, key.1.as_deref(), PLUGIN_CHECK_TIMEOUT, None)
            .await;
        let value = parsed(answer).unwrap_or_else(|message| Check::Error { message });
        *cache = Some(Cached {
            key,
            ttl: check_ttl(&value),
            value: value.clone(),
            settled: Instant::now(),
        });
        value
    }
}

fn parsed<T: serde::de::DeserializeOwned>(answer: Result<Value, String>) -> Result<T, String> {
    serde_json::from_value(answer?).map_err(|error| error.to_string())
}

/// An answer that says nothing is asked for again soon.
fn check_ttl(check: &Check) -> Duration {
    if matches!(check, Check::Current | Check::Available { .. }) {
        CHECK_TTL
    } else {
        SHORT_TTL
    }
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
type InspectionCache = Cached<ProviderCommand, (Inspection, Option<PathBuf>)>;
type CheckCache = Cached<(ProviderCommand, String), Check>;
type PluginInspectionCache = Cached<PluginLaunch, Inspection>;
type PluginCheckCache = Cached<(PluginLaunch, Option<String>), Check>;

#[derive(Default)]
struct ReadCaches {
    inspection: Mutex<Option<InspectionCache>>,
    check: Mutex<Option<CheckCache>>,
    plugin_inspection: Mutex<Option<PluginInspectionCache>>,
    plugin_check: Mutex<Option<PluginCheckCache>>,
}

#[derive(Default)]
struct Registry {
    latest: HashMap<String, RetainedUpdate>,
    observers: HashMap<String, (String, OutboundSender)>,
    caches: HashMap<String, Arc<ReadCaches>>,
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
        let plugin = agent.plugin_installation(provider).await?;
        let updates = match &plugin {
            Some(plugin) => plugin.updates(),
            None => agent
                .resolved_provider(provider)
                .await?
                .is_some_and(|resolved| CliDef::of(resolved.kind).is_some()),
        };
        if !updates {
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
            let result = match plugin {
                Some(plugin) => service.run_plugin(&name, &plugin).await,
                None => service.run_command(&agent, &name).await.map(Some),
            };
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
        registry
            .caches
            .entry(provider.to_owned())
            .or_default()
            .clone()
    }

    async fn report(&self, provider: &str, r#type: OutputType, text: String) {
        let mut registry = self.registry.lock().await;
        let observers = registry.observers(provider);
        if let Some(update) = registry.latest.get_mut(provider) {
            let kept = update.append(Output { r#type, text });
            progress(observers, provider, &update.operation, Some(kept)).await;
        }
    }

    async fn settle(&self, provider: &str, result: Result<Option<String>, String>) {
        let mut registry = self.registry.lock().await;
        if result.is_ok() {
            // An in-flight read can finish against its old cache without restoring stale data.
            registry.caches.remove(provider);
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
            Ok(message) => Operation::Succeeded {
                id,
                started_at,
                finished_at,
                message,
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

    /// Lets a plugin update its provider, for as long as that takes.
    async fn run_plugin(
        &self,
        provider: &str,
        plugin: &PluginInstallation,
    ) -> Result<Option<String>, String> {
        let show = async |report: Value| {
            if let Ok(Output { r#type, text }) = serde_json::from_value(report) {
                self.report(provider, r#type, text).await;
            }
        };
        let (sender, mut reports) = mpsc::unbounded_channel();
        let update = plugin.call(InstallationCall::Update, None, NO_TIMEOUT, Some(sender));
        tokio::pin!(update);
        let answer = loop {
            tokio::select! {
                biased;
                Some(report) = reports.recv() => show(report).await,
                answer = &mut update => break answer?,
            }
        };
        while let Ok(report) = reports.try_recv() {
            show(report).await;
        }
        let message = answer["message"].as_str().map(str::to_owned);
        if answer["status"] == "succeeded" {
            Ok(message)
        } else {
            Err(message.unwrap_or_else(|| format!("Provider {provider} did not update")))
        }
    }

    /// Run the CLI's own updater. `Ok` is the message for a finished update.
    async fn run_command(&self, agent: &AgentService, provider: &str) -> Result<String, String> {
        let unsupported = || format!("Provider {provider} cannot update itself");
        let mut command = agent
            .installation_command(provider)
            .await?
            .ok_or_else(unsupported)?;
        let cli = CliDef::of(command.kind).ok_or_else(unsupported)?;
        let executable = command
            .locate()
            .ok_or_else(|| format!("{} is not installed", cli.name))?;
        if command.kind == ProviderKind::Codex
            && let Some(home) = codex_standalone_home(&canonical(&executable))
        {
            command.env.insert("CODEX_HOME".into(), home);
        }
        let (mut updater, line) = command.subcommand(&executable, cli.update);
        self.report(provider, OutputType::Message, format!("Running {line}\n"))
            .await;
        let mut child = updater.spawn().map_err(|error| error.to_string())?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let (status, (), ()) = tokio::try_join!(
            child.wait(),
            self.read_stream(provider, OutputType::Stdout, stdout),
            self.read_stream(provider, OutputType::Stderr, stderr),
        )
        .map_err(|error| error.to_string())?;
        if status.success() {
            Ok(cli.updated())
        } else {
            Err(exit_message(&line, status))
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
        let (command, config) = agent.claude_installation_launch(provider).await?;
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
        if let Some(plugin) = agent.plugin_installation(provider).await? {
            let caches = self.read_caches(provider, refresh).await;
            return Ok(Some(ProviderInstallation {
                install_url: plugin.metadata.install_url.clone(),
                update_url: plugin.metadata.update_url.clone(),
                can_update: plugin.updates().then_some(true),
                inspection: plugin.inspect(&caches, refresh).await,
            }));
        }
        let Some(command) = agent.installation_command(provider).await? else {
            return Ok(None);
        };
        let Some(cli) = CliDef::of(command.kind) else {
            let inspection = match command.locate() {
                None => Inspection::NotInstalled,
                Some(path) => {
                    let probe = paseo_agent::providers::probe_cli_version(
                        &path,
                        &command.args,
                        &command.env,
                    );
                    Inspection::Installed {
                        version: probe.await.ok(),
                    }
                }
            };
            let resolved = agent.resolved_provider(provider).await?;
            return Ok(Some(ProviderInstallation {
                install_url: resolved.and_then(|resolved| resolved.docs_url),
                update_url: None,
                can_update: Some(false),
                inspection: Some(inspection),
            }));
        };
        let caches = self.read_caches(provider, refresh).await;
        let (inspection, _) = Self::read_inspection(&caches, &cli, command, refresh).await;
        Ok(Some(ProviderInstallation {
            install_url: Some(cli.install_url.into()),
            update_url: cli.update_url.map(Into::into),
            can_update: Some(true),
            inspection: Some(inspection),
        }))
    }

    async fn read_inspection(
        caches: &ReadCaches,
        cli: &CliDef,
        command: ProviderCommand,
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
        let path = command.locate();
        let version = match &path {
            None => None,
            Some(_) if command.kind == ProviderKind::Claude => Some(
                ClaudeCliLocator::with_executable(&command.executable)
                    .probe_version_with(&command.args, &command.env)
                    .await
                    .map(|probe| probe.version)
                    .map_err(|error| error.to_string()),
            ),
            Some(path) => Some(
                command
                    .read(path, &["--version"], VERSION_TIMEOUT)
                    .await
                    .map(|(stdout, stderr)| {
                        cli.version_label(if stdout.is_empty() { &stderr } else { &stdout })
                    }),
            ),
        };
        let inspection = match version {
            None => Inspection::NotInstalled,
            Some(Ok(version)) => Inspection::Installed { version },
            Some(Err(message)) => Inspection::Error { message },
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
        if let Some(plugin) = agent.plugin_installation(provider).await? {
            if !plugin.metadata.has_check_for_updates {
                return Ok(None);
            }
            let caches = self.read_caches(provider, refresh).await;
            return Ok(Some(plugin.check(&caches, refresh).await));
        }
        let Some(command) = agent.installation_command(provider).await? else {
            return Ok(None);
        };
        let Some(cli) = CliDef::of(command.kind).filter(|cli| cli.checks) else {
            return Ok(None);
        };
        let caches = self.read_caches(provider, refresh).await;
        let (inspection, path) =
            Self::read_inspection(&caches, &cli, command.clone(), refresh).await;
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
        let command = &key.0;
        let executable = path.unwrap_or_else(|| command.executable.clone());
        let value = if command.kind == ProviderKind::Omp {
            match command
                .read(&executable, &["update", "--check"], OMP_CHECK_TIMEOUT)
                .await
            {
                Ok((stdout, stderr)) => omp_check(format!("{stdout}\n{stderr}").trim()),
                Err(message) => Check::Error { message },
            }
        } else {
            let fetch = self.fetch.clone();
            let command = command.clone();
            let release =
                tokio::task::spawn_blocking(move || latest_release(&command, &executable, &*fetch))
                    .await
                    .map_err(|error| error.to_string())?;
            release_check(&key.1, release)
        };
        *cache = Some(Cached {
            key,
            ttl: check_ttl(&value),
            value: value.clone(),
            settled: Instant::now(),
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

/// The body at `url`, or for a GitHub release page the address it redirects to.
fn fetch_release(url: &str) -> Result<String, String> {
    let args: &[&str] = if url == CODEX_RELEASE_PAGE {
        &["-fsSI", "-o", "/dev/null", "-w", "%{redirect_url}"]
    } else {
        &["-fsSL"]
    };
    let output = run_bounded_capturing_output(
        Command::new("curl")
            .args(args)
            .args(["--max-time", "20", url]),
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

/// Symlinks resolved, so Homebrew and standalone installs show their real location.
fn canonical(executable: &Path) -> PathBuf {
    executable
        .canonicalize()
        .unwrap_or_else(|_| executable.to_owned())
}

/// `codex update` recognizes a standalone install only under its own `CODEX_HOME`, which an
/// account's `CODEX_HOME` would hide.
fn codex_standalone_home(executable: &Path) -> Option<String> {
    let separator = std::path::MAIN_SEPARATOR;
    let path = executable.to_string_lossy();
    let end = path.rfind(&format!(
        "{separator}packages{separator}standalone{separator}"
    ))?;
    (end > 0).then(|| path[..end].to_owned())
}

fn release_field(url: &str, body: &str, field: &str) -> Result<String, String> {
    let data: Value = serde_json::from_str(body).map_err(|error| error.to_string())?;
    data[field]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{url} has no {field}"))
}

/// The version a Homebrew cask offers, which can lag the upstream release.
fn cask_release(executable: &Path, fetch: &ReleaseFetcher) -> Option<Result<String, String>> {
    let path = canonical(executable);
    let path = path.to_string_lossy();
    let (_, rest) = path.split_once("/Caskroom/")?;
    let (cask, _) = rest.split_once('/')?;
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
    Some(fetch(&url).and_then(|body| release_field(&url, &body, "version")))
}

/// The newest version that the CLI's own updater would install.
fn latest_release(
    command: &ProviderCommand,
    executable: &Path,
    fetch: &ReleaseFetcher,
) -> Result<String, String> {
    match command.kind {
        ProviderKind::Pi => release_field(PI_RELEASE_API, &fetch(PI_RELEASE_API)?, "version"),
        ProviderKind::Codex => {
            cask_release(executable, fetch).unwrap_or_else(|| codex_release(fetch))
        }
        _ => cask_release(executable, fetch).unwrap_or_else(|| {
            let config = paseo_agent::login_shell::claude_config_dir(&command.env)
                .unwrap_or_else(|_| PathBuf::from(expand_tilde("~/.claude")));
            claude_release(&config, fetch)
        }),
    }
}

/// The latest GitHub release, tagged `rust-v<version>`.
fn codex_release(fetch: &ReleaseFetcher) -> Result<String, String> {
    let tag = match fetch(CODEX_RELEASE_API) {
        Ok(body) => release_field(CODEX_RELEASE_API, &body, "tag_name")?,
        // GitHub limits anonymous API reads. The release page still names the tag.
        Err(error)
            if ["error: 403", "error: 429"]
                .iter()
                .any(|code| error.contains(code)) =>
        {
            fetch(CODEX_RELEASE_PAGE)?
                .trim()
                .strip_prefix("https://github.com/openai/codex/releases/tag/")
                .filter(|tag| !tag.is_empty() && !tag.contains('/'))
                .ok_or_else(|| format!("{CODEX_RELEASE_PAGE} did not redirect to a release tag"))?
                .to_owned()
        }
        Err(error) => return Err(error),
    };
    Ok(tag.strip_prefix("rust-v").unwrap_or(&tag).to_owned())
}

fn claude_release(config: &Path, fetch: &ReleaseFetcher) -> Result<String, String> {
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

/// Upstream `readOmpUpdateCheck`: the answer of `omp update --check`. Other text, such as an
/// install that another tool keeps up to date, is reported as is.
fn omp_check(output: &str) -> Check {
    static AVAILABLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"New version available:\s*(\S+)").expect("valid version pattern")
    });
    if let Some(found) = AVAILABLE.captures(output) {
        Check::Available {
            versions: Some(vec![found[1].to_owned()]),
            message: None,
        }
    } else if output.to_ascii_lowercase().contains("already up to date") {
        Check::Current
    } else if output.is_empty() {
        unknown("omp update --check printed nothing")
    } else {
        unknown(output)
    }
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

/// A `major.minor.patch` release, with its text and whether it is a prerelease.
fn parse_release(value: &str) -> Option<([u64; 3], bool, &str)> {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(\d+)\.(\d+)\.(\d+)(-[0-9A-Za-z.-]+)?").expect("valid version pattern")
    });
    let found = VERSION.captures(value)?;
    let number = |index: usize| found[index].parse().ok();
    Some((
        [number(1)?, number(2)?, number(3)?],
        found.get(4).is_some(),
        found.get(0)?.as_str(),
    ))
}

/// Upstream `compareWithLatestRelease`: a prerelease comes before the release with its numbers.
fn compare_versions(installed: &str, latest: &str) -> Check {
    let Some((current, current_pre, current_text)) = parse_release(installed) else {
        return unknown("The installed version is not readable");
    };
    let Some((release, release_pre, release_text)) = parse_release(latest) else {
        return unknown(format!("Unrecognized release {latest}"));
    };
    if release == current && release_pre && current_pre && release_text != current_text {
        return unknown(format!("Cannot compare {current_text} with {release_text}"));
    }
    if (release, !release_pre) > (current, !current_pre) {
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
    fn prereleases_come_before_their_release() {
        for (installed, latest, newer) in [
            ("0.200.0-alpha.1", "0.200.0", true),
            ("0.200.0", "0.200.0-alpha.1", false),
            ("0.200.0-alpha.1", "0.200.0-alpha.1", false),
            ("0.200.0", "0.201.0-alpha.1", true),
            ("1.9.0", "1.10.0", true),
        ] {
            let check = compare_versions(installed, latest);
            assert_eq!(matches!(check, Check::Available { .. }), newer, "{latest}");
            assert_eq!(matches!(check, Check::Current), !newer, "{latest}");
        }
        assert!(matches!(
            compare_versions("0.200.0-alpha.1", "0.200.0-alpha.2"),
            Check::Unknown { message: Some(message) }
                if message == "Cannot compare 0.200.0-alpha.1 with 0.200.0-alpha.2"
        ));
    }

    #[test]
    fn codex_releases_come_from_the_page_while_the_api_is_throttled() {
        let fetch = |page: &'static str| {
            move |url: &str| match url {
                CODEX_RELEASE_API => Err("curl: (22) The requested URL returned error: 403".into()),
                CODEX_RELEASE_PAGE => Ok(page.to_owned()),
                _ => panic!("unexpected lookup {url}"),
            }
        };
        assert_eq!(
            codex_release(&fetch(
                "https://github.com/openai/codex/releases/tag/rust-v0.179.0"
            )),
            Ok("0.179.0".into())
        );
        for page in ["", "https://github.com/login"] {
            assert!(codex_release(&fetch(page)).is_err(), "{page}");
        }
        assert_eq!(
            codex_release(&|_| Err("offline".into())),
            Err("offline".into())
        );
    }

    #[test]
    fn standalone_codex_is_updated_in_the_home_that_owns_it() {
        let home = |path: &str| codex_standalone_home(Path::new(path));
        #[cfg(unix)]
        assert_eq!(
            home("/home/me/.codex/packages/standalone/releases/1/codex").as_deref(),
            Some("/home/me/.codex")
        );
        assert_eq!(home("/opt/homebrew/bin/codex"), None);
    }

    #[test]
    fn version_output_is_reduced_to_the_version() {
        for (kind, output, version) in [
            (ProviderKind::Codex, "codex-cli 0.179.0\n", "0.179.0"),
            (
                ProviderKind::Copilot,
                "GitHub Copilot CLI 1.0.3.\nRun 'copilot update'",
                "1.0.3",
            ),
            (ProviderKind::OpenCode, "opencode 1.2.3", "1.2.3"),
            (ProviderKind::Pi, "1.11.0", "1.11.0"),
            (ProviderKind::Omp, "omp/18.6.1", "18.6.1"),
        ] {
            let label = CliDef::of(kind).unwrap().version_label(output);
            assert_eq!(label.as_deref(), Some(version));
        }
        assert_eq!(
            CliDef::of(ProviderKind::Pi).unwrap().version_label(""),
            None
        );
    }

    #[test]
    fn omp_answers_its_own_update_check() {
        assert!(matches!(
            omp_check("Checking\nNew version available: 18.7.0"),
            Check::Available { versions: Some(versions), .. } if versions == ["18.7.0"]
        ));
        assert!(matches!(omp_check("Already up to date"), Check::Current));
        for (output, reported) in [
            ("Managed by mise", "Managed by mise"),
            ("", "omp update --check printed nothing"),
        ] {
            assert!(matches!(
                omp_check(output),
                Check::Unknown { message: Some(message) } if message == reported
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
            let url = claude_release(dir, &|url| Ok(url.to_owned())).unwrap();
            assert_eq!(
                url,
                format!("https://downloads.claude.ai/claude-code-releases/{channel}")
            );
        }
    }
}
