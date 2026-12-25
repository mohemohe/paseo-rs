//! `paseo-rs hub init`, and what follows a login in a terminal: a guided setup of the login, the
//! daemon and a first trigger (upstream `init.ts`, `init-plan.ts` and `starter-*.ts`).
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use paseo_client::providers_snapshot_request;
use paseo_core::atomic_file::write_file_atomic;
use paseo_core::git_remote::parse_git_remote_location;
use paseo_protocol::hub::{HubConnectionState, HubRelationshipStatus};
use paseo_protocol::{
    DaemonPermission, OptionalNullable, ProviderSnapshotEntry, ProviderStatus,
    SessionOutboundMessage,
};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::time::{Instant, sleep};

use super::api::{Organization, Resources};
use super::credentials::{Credentials, Login, normalize_origin};
use super::deploy::{TRIGGERS, current_dir};
use super::{Authority, DEFAULT_ORIGIN, Daemon, authorize, connect_daemon, permission_name};
use crate::client::{ClientError, new_request_id};
use crate::commands::prompts::{Prompts, can_ask};
use crate::home::{GlobalOptions, env_var_raw};
use crate::output::CliError;

const READY_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const CANCELLED: &str = "HUB_INIT_CANCELLED";

struct Setup<'a> {
    global: &'a GlobalOptions,
    credentials: Credentials,
    prompts: Prompts,
}

pub async fn init(global: &GlobalOptions) -> Result<(), CliError> {
    if !can_ask(global) {
        return Err(CliError::new(
            "HUB_INIT_INTERACTIVE_REQUIRED",
            "paseo-rs hub init requires a TTY.",
        ));
    }
    match Setup::new(global).run().await {
        Err(error) if error.code == CANCELLED => {
            eprintln!("{}", error.message);
            Ok(())
        }
        result => result,
    }
}

/// Offers to connect the daemon to the Hub at `origin`, where the person just logged in.
pub async fn after_login(global: &GlobalOptions, origin: &str) -> Result<(), CliError> {
    let mut setup = Setup::new(global);
    let status = setup.status().await?;
    match Relation::of(&status, origin) {
        Relation::Connected(_) => {
            let permissions = status.permissions.iter().copied().map(permission_name);
            let mut permissions = permissions.collect::<Vec<_>>().join(", ");
            if permissions.is_empty() {
                permissions = "None".to_owned();
            }
            eprintln!("This daemon is already connected to {origin}. Permissions: {permissions}.");
        }
        Relation::Pending => {
            setup.wait_until_connected(origin).await?;
        }
        Relation::Elsewhere(other) => eprintln!(
            "This daemon is connected to {other}. Disconnect it before connecting to {origin}."
        ),
        Relation::None => {
            let question = "Connect this daemon to Paseo Hub?\n\n\
                Connecting lets Hub identify this daemon and show whether it is online.\n\
                It does not allow Hub to create workspaces or run agents.\n";
            if setup.confirm(question, true)? {
                let question = "Allow Hub automations to run agents on this daemon?\n\n\
                    This lets workflows triggered from GitHub, Slack, Discord, Linear, and other \
                    integrations create workspaces and run agents here.\n\
                    Agents can access files and run commands allowed by their workspace runtime.\n";
                let execute = setup.confirm(question, false)?;
                let permissions = execute.then_some(DaemonPermission::HubExecute);
                setup
                    .connect(origin, permissions.into_iter().collect())
                    .await?;
                if !execute {
                    eprintln!(
                        "Daemon connected with no permissions.\n\nEnable Hub automations later:\n  \
                         paseo-rs hub permissions grant hub.execute"
                    );
                }
            } else {
                eprintln!(
                    "Skipped daemon connection. Connect later with: paseo-rs hub connect {origin}"
                );
            }
        }
    }
    eprintln!(
        "Configure triggers in Hub: {origin}/triggers\nOr scaffold triggers as code: paseo-rs hub init"
    );
    Ok(())
}

/// How a daemon stands to a Hub.
#[derive(Debug, PartialEq, Eq)]
enum Relation {
    /// With the ID of the daemon there.
    Connected(String),
    Pending,
    Elsewhere(String),
    None,
}

impl Relation {
    fn of(status: &HubRelationshipStatus, origin: &str) -> Self {
        use HubConnectionState as State;
        let Some(own) = status.hub_origin.0.as_deref() else {
            return Self::None;
        };
        match (status.state, &status.daemon_id.0) {
            (State::NotConnected | State::Revoked, _) => Self::None,
            (State::Connected, Some(id)) if own == origin => Self::Connected(id.clone()),
            (State::Connecting | State::Reconnecting, _) if own == origin => Self::Pending,
            _ => Self::Elsewhere(own.to_owned()),
        }
    }
}

fn cancelled(message: impl Into<String>) -> CliError {
    CliError::new(CANCELLED, message)
}

fn stopped() -> CliError {
    cancelled("Hub init cancelled.")
}

fn required(value: &str) -> Option<String> {
    let blank = value.trim().is_empty();
    blank.then(|| "A value is required".to_owned())
}

impl<'a> Setup<'a> {
    fn new(global: &'a GlobalOptions) -> Self {
        Self {
            global,
            credentials: Credentials::new(global),
            prompts: Prompts::terminal(),
        }
    }

    fn confirm(&mut self, message: &str, default: bool) -> Result<bool, CliError> {
        self.prompts.confirm(message, default).ok_or_else(stopped)
    }

    fn select(
        &mut self,
        message: &str,
        options: &[&str],
        default: Option<usize>,
    ) -> Result<usize, CliError> {
        let selected = self.prompts.select(message, options, default);
        selected.ok_or_else(stopped)
    }

    fn text(&mut self, message: &str, default: Option<&str>) -> Result<String, CliError> {
        let answer = self.prompts.text(message, default, required);
        Ok(answer.ok_or_else(stopped)?.trim().to_owned())
    }

    async fn status(&self) -> Result<HubRelationshipStatus, CliError> {
        let mut daemon = Daemon::connect(self.global).await?;
        let status = daemon.status().await;
        daemon.0.close().await;
        status
    }

    async fn run(mut self) -> Result<(), CliError> {
        eprintln!("Set up Paseo Hub");
        let root = current_dir()?;
        let origin = self.login().await?;
        let daemon_id = self.daemon(&origin).await?;
        let authority = Authority::of(origin.clone(), Credentials::new(self.global));
        let api_key = authority.credential()?;
        let organization = authority.organization(&api_key);
        let resources = resources(organization).await?;
        let connection = self.choose_connection(&resources, &root).await?;
        let daemon = resources.daemons.iter().find(|own| own.id == daemon_id);
        let daemon = daemon.ok_or_else(|| {
            CliError::new(
                "HUB_DAEMON_RESOURCE_MISSING",
                "The connected daemon is not available in this Hub organization. \
                 Reconnect it and try again.",
            )
        })?;
        eprintln!("Connected as {}", daemon.slug);
        let agent = self.choose_agent(&root).await?;
        let user = self.identity(&connection).await?;
        let scaffold = Scaffold::new(&connection, &user, &daemon.slug, &root, &agent)?;

        organization.validate_trigger(&scaffold.yaml).await?;
        eprintln!("Dry run passed");
        let path = &scaffold.path;
        if prepare(&root, path)? {
            let question = format!("Replace the existing {path}?");
            if !self.confirm(&question, false)? {
                return Err(cancelled(format!("{path} left unchanged.")));
            }
        }
        write_file_atomic(&root.join(path), scaffold.yaml.as_bytes())
            .map_err(|error| CliError::unknown(format!("{path}: {error}")))?;
        eprintln!("Created {path}");

        let deploy = self.confirm("Deploy now?", true)?;
        if deploy {
            organization.install_trigger(&scaffold.yaml).await?;
            eprintln!("Deployed");
        } else {
            eprintln!("Skipped deployment. Run `paseo-rs hub deploy` when ready.");
        }
        eprintln!(
            "\nTest your trigger: {}\nManage it at {origin}/triggers\n",
            scaffold.test
        );
        let ready = if deploy {
            "Hub is ready"
        } else {
            "Hub trigger is ready"
        };
        eprintln!("{ready}");
        Ok(())
    }

    /// Returns the origin of a Hub with a stored login.
    async fn login(&mut self) -> Result<String, CliError> {
        let active = self.credentials.active()?.map(|login| login.origin);
        let own = active.filter(|origin| origin != DEFAULT_ORIGIN);
        let options = ["hub.paseo.sh", "Custom endpoint…"];
        let default = usize::from(own.is_some());
        let origin = if self.select("Hub endpoint", &options, Some(default))? == 0 {
            DEFAULT_ORIGIN.to_owned()
        } else {
            let default = own.or_else(|| env_var_raw("PASEO_HUB_URL"));
            let invalid = |origin: &str| {
                let invalid = normalize_origin(origin.trim()).is_err();
                invalid.then(|| "Enter a valid Hub URL".to_owned())
            };
            let answer = self
                .prompts
                .text("Custom Hub URL", default.as_deref(), invalid);
            normalize_origin(answer.ok_or_else(stopped)?.trim())?
        };
        if self.credentials.get(&origin)?.is_none() {
            eprintln!("Logging in to {origin}");
            let credential = authorize(&origin).await?;
            self.credentials.save(Login {
                origin: origin.clone(),
                credential,
            })?;
        }
        eprintln!("Logged in to {origin}");
        Ok(origin)
    }

    /// Returns the ID of the daemon at the Hub, once it is connected and may run agents.
    async fn daemon(&mut self, origin: &str) -> Result<String, CliError> {
        let status = self.status().await?;
        match Relation::of(&status, origin) {
            Relation::Connected(id) => {
                if !status.permissions.contains(&DaemonPermission::HubExecute) {
                    return Err(CliError::new(
                        "HUB_DAEMON_EXECUTION_NOT_ALLOWED",
                        "This daemon is connected to Hub but cannot run Hub automations. Run \
                         `paseo-rs hub permissions grant hub.execute`, then run Hub init again.",
                    ));
                }
                Ok(id)
            }
            Relation::Pending => self.wait_until_connected(origin).await,
            Relation::Elsewhere(other) => Err(CliError::new(
                "HUB_DAEMON_ALREADY_CONNECTED",
                format!(
                    "This daemon is connected to {other}. Disconnect it before running Hub init \
                     for {origin}."
                ),
            )),
            Relation::None => {
                let question = format!(
                    "Connect this daemon to {origin} and allow Hub workflows to create and \
                     control workspaces and agents?"
                );
                if !self.confirm(&question, true)? {
                    let message = "A connected daemon is required to create the trigger.";
                    return Err(cancelled(message));
                }
                self.connect(origin, vec![DaemonPermission::HubExecute])
                    .await
            }
        }
    }

    async fn connect(
        &self,
        origin: &str,
        permissions: Vec<DaemonPermission>,
    ) -> Result<String, CliError> {
        let authority = Authority::of(origin.to_owned(), Credentials::new(self.global));
        connect_daemon(self.global, &authority, permissions).await?;
        self.wait_until_connected(origin).await
    }

    async fn wait_until_connected(&self, origin: &str) -> Result<String, CliError> {
        eprintln!("Waiting for the daemon to connect");
        let mut daemon = Daemon::connect(self.global).await?;
        let deadline = Instant::now() + READY_TIMEOUT;
        let id = async {
            loop {
                match Relation::of(&daemon.status().await?, origin) {
                    Relation::Connected(id) => return Ok(id),
                    Relation::Pending => {}
                    Relation::Elsewhere(other) => {
                        return Err(CliError::new(
                            "HUB_DAEMON_ALREADY_CONNECTED",
                            format!(
                                "This daemon connected to {other} while Hub init was waiting for \
                                 {origin}."
                            ),
                        ));
                    }
                    Relation::None => {
                        return Err(CliError::new(
                            "HUB_DAEMON_CONNECTION_LOST",
                            "The daemon lost its Hub relationship while Hub init was waiting for \
                             it.",
                        ));
                    }
                }
                if Instant::now() >= deadline {
                    return Err(CliError::new(
                        "HUB_DAEMON_CONNECTION_TIMEOUT",
                        "The daemon did not connect within 60 seconds. Check \
                         `paseo-rs hub status`, then run Hub init again.",
                    ));
                }
                sleep(POLL_INTERVAL).await;
            }
        }
        .await;
        daemon.0.close().await;
        id
    }

    async fn choose_connection(
        &mut self,
        resources: &Resources,
        root: &Path,
    ) -> Result<Connection, CliError> {
        let remote = output("git", &["remote", "get-url", "origin"], root).await;
        let repository = remote.as_deref().and_then(github_repository);
        let mut connections = Connection::all(resources, repository.as_deref());
        if connections.is_empty() {
            return Err(cancelled(
                "No Hub app connection is ready for this trigger.\nConnect GitHub, Slack, or \
                 Discord in Hub → Apps, then run `paseo-rs hub init` again.",
            ));
        }
        eprintln!(
            "Only configured Hub app connections are shown. To add another, open Hub → Apps, \
             then run `paseo-rs hub init` again."
        );
        let labels: Vec<_> = connections.iter().map(|own| own.label.as_str()).collect();
        let index = match &labels[..] {
            [only] => {
                eprintln!("Using {only}");
                0
            }
            labels => self.select("Trigger connection", labels, None)?,
        };
        Ok(connections.swap_remove(index))
    }

    async fn choose_agent(&mut self, root: &Path) -> Result<Agent, CliError> {
        eprintln!("Discovering agent runtimes");
        let mut providers = self.providers(root).await?;
        let labels: Vec<_> = providers.iter().map(|own| own.label.as_str()).collect();
        let index = self.select("Starter agent provider", &labels, None)?;
        let provider = providers.swap_remove(index);
        let mut choose = |message: &str, choices: &[Choice]| {
            let suggested = choices.iter().position(|choice| choice.suggested);
            let labels: Vec<_> = choices.iter().map(|own| own.label.as_str()).collect();
            let index = self.select(message, &labels, suggested)?;
            Ok::<_, CliError>(choices[index].id.clone())
        };
        Ok(Agent {
            model: choose("Starter agent model", &provider.models)?,
            mode: choose("Starter agent mode", &provider.modes)?,
            provider: provider.id,
        })
    }

    /// The providers with models and modes, once the daemon knows them.
    async fn providers(&self, root: &Path) -> Result<Vec<Provider>, CliError> {
        let unavailable = |message: &str| CliError::new("HUB_AGENT_RUNTIME_REQUIRED", message);
        let mut daemon = Daemon::connect(self.global).await?;
        let deadline = Instant::now() + READY_TIMEOUT;
        let cwd = root.to_string_lossy();
        let providers = async {
            loop {
                let id = new_request_id();
                let request = providers_snapshot_request(&id, Some(&cwd));
                let response = daemon.0.request(request, &id).await;
                let response = response.map_err(ClientError::into_cli_error)?;
                let SessionOutboundMessage::GetProvidersSnapshotResponse { payload } = response
                else {
                    return Err(CliError::unknown("Unexpected providers snapshot response"));
                };
                let entries = payload.resolved_entries().map_err(CliError::unknown)?;
                let mut providers: Vec<_> = entries.iter().filter_map(Provider::of).collect();
                if !providers.is_empty() {
                    providers.retain(|provider| !provider.modes.is_empty());
                    if providers.is_empty() {
                        return Err(unavailable(
                            "No agent runtime with an execution mode is available from this \
                             daemon. Configure one, then run paseo-rs hub init again.",
                        ));
                    }
                    return Ok(providers);
                }
                let loading = |entry: &ProviderSnapshotEntry| {
                    entry.is_enabled() && entry.status == ProviderStatus::Loading
                };
                if !entries.is_empty() && !entries.iter().any(loading) {
                    return Err(unavailable(
                        "No usable agent runtime is available from this daemon. Configure an \
                         enabled provider with a selectable model, then run paseo-rs hub init \
                         again.",
                    ));
                }
                if Instant::now() >= deadline {
                    return Err(CliError::new(
                        "HUB_AGENT_RUNTIME_TIMEOUT",
                        "Agent runtime discovery did not finish within 60 seconds. Check the \
                         daemon's provider configuration, then run paseo-rs hub init again.",
                    ));
                }
                sleep(POLL_INTERVAL).await;
            }
        }
        .await;
        daemon.0.close().await;
        providers
    }

    /// The only account whose messages start the trigger.
    async fn identity(&mut self, connection: &Connection) -> Result<String, CliError> {
        let (what, login) = match connection.app {
            App::Github { .. } => {
                let login = output("gh", &["api", "user", "--jq", ".login"], Path::new("."));
                ("GitHub username", login.await)
            }
            App::Slack => ("Slack member ID", None),
            App::Discord => ("Discord user ID", None),
        };
        let question = format!("Your {what} (only this user can trigger the bot)");
        self.text(&question, login.as_deref())
    }
}

async fn resources(organization: Organization<'_>) -> Result<Resources, CliError> {
    eprintln!("Loading Hub connections");
    organization.resources().await.map_err(|error| {
        let error = CliError::from(error);
        if matches!(&*error.code, "HUB_NOT_FOUND" | "HUB_INVALID_RESPONSE") {
            return CliError::new(
                "HUB_UPDATE_REQUIRED",
                "This Hub needs an update before guided setup can use organization triggers. \
                 Update Hub and try again.",
            );
        }
        error
    })
}

/// What `command` prints, if it succeeds.
async fn output(command: &str, args: &[&str], directory: &Path) -> Option<String> {
    let output = Command::new(command)
        .args(args)
        .current_dir(directory)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !text.is_empty()).then_some(text)
}

/// `owner/name`, if the remote is on github.com.
fn github_repository(remote: &str) -> Option<String> {
    let location = parse_git_remote_location(remote)?;
    let path = location.path;
    let segments = path.split('/').filter(|segment| !segment.is_empty());
    (location.host == "github.com" && segments.count() == 2).then_some(path)
}

enum App {
    Github { repository: String },
    Slack,
    Discord,
}

/// Where the messages of a trigger come from.
struct Connection {
    app: App,
    slug: String,
    label: String,
}

impl Connection {
    fn all(resources: &Resources, repository: Option<&str>) -> Vec<Self> {
        let github = resources.github.iter().filter_map(|own| {
            let repository = repository?;
            let known = own.repositories.iter().any(|known| known == repository);
            known.then(|| Self {
                app: App::Github {
                    repository: repository.to_owned(),
                },
                slug: own.slug.clone(),
                label: format!("GitHub — {repository}"),
            })
        });
        let slack = resources.slack.iter().map(|own| Self {
            app: App::Slack,
            slug: own.slug.clone(),
            label: format!("Slack — {}", own.team_name),
        });
        let discord = resources.discord.iter().map(|own| Self {
            app: App::Discord,
            slug: own.slug.clone(),
            label: format!("Discord — {}", own.guild_name),
        });
        github.chain(slack).chain(discord).collect()
    }
}

struct Choice {
    id: String,
    label: String,
    suggested: bool,
}

struct Provider {
    id: String,
    label: String,
    models: Vec<Choice>,
    modes: Vec<Choice>,
}

impl Provider {
    /// `None` if it cannot run an agent.
    fn of(entry: &ProviderSnapshotEntry) -> Option<Self> {
        if entry.status != ProviderStatus::Ready || !entry.is_enabled() {
            return None;
        }
        let models = entry.models.iter().flatten();
        let models: Vec<_> = models
            .filter(|model| model.is_selectable != Some(false))
            .map(|model| Choice {
                id: model.id.clone(),
                label: model.label.clone(),
                suggested: model.is_default == Some(true),
            })
            .collect();
        if models.is_empty() {
            return None;
        }
        let default = match &entry.default_mode_id {
            OptionalNullable::Value(id) => Some(id),
            _ => None,
        };
        let modes = entry.modes.iter().flatten().map(|mode| Choice {
            id: mode.id.clone(),
            label: mode.label.clone(),
            suggested: Some(&mode.id) == default,
        });
        let label = entry.label.clone();
        Some(Self {
            id: entry.provider.clone(),
            label: label.unwrap_or_else(|| entry.provider.clone()),
            models,
            modes: modes.collect(),
        })
    }
}

struct Agent {
    provider: String,
    model: String,
    mode: String,
}

/// A first trigger, which only one account can start.
struct Scaffold {
    path: String,
    yaml: String,
    /// How to start it.
    test: String,
}

impl Scaffold {
    fn new(
        connection: &Connection,
        user: &str,
        daemon: &str,
        root: &Path,
        agent: &Agent,
    ) -> Result<Self, CliError> {
        let (app, event, filters, test) = match &connection.app {
            App::Github { repository } => (
                "github",
                "github.issue_comment",
                json!({"repo": repository, "contains": "@paseo", "from_users": [user]}),
                format!("Comment `@paseo have a look` on {repository}."),
            ),
            App::Slack => (
                "slack",
                "slack.mention",
                json!({"from_users": [user]}),
                "Mention `@Paseo have a look` in Slack.".to_owned(),
            ),
            App::Discord => (
                "discord",
                "discord.mention",
                json!({"from_users": [user]}),
                "Mention `@Paseo have a look` in Discord.".to_owned(),
            ),
        };
        let replies = !matches!(connection.app, App::Github { .. });
        let reply = if replies {
            "Answer with hub.reply, then "
        } else {
            ""
        };
        let mut document = json!({
            "name": format!("{app}-help"),
            "enabled": true,
            "on": {event: {"connection": connection.slug, "filters": filters}},
            "max_runtime": "2h",
            "run": {
                "target": {"daemon": daemon, "cwd": root},
                "agent": {"provider": agent.provider, "model": agent.model, "mode": agent.mode},
                "continuation": {"mode": "conversation"},
                "max_runtime": "90m",
                "idle_timeout": "10m",
                "prompt": format!(
                    "{reply}complete this request and call hub.finish_execution when done.\n\n\
                     <user-prompt>\n${{{{ paseo.prompt }}}}\n</user-prompt>\n"
                ),
            },
        });
        if replies {
            let once = json!({"max": 1, "required": true});
            document["run"]["outputs"] = json!({format!("{app}.reply"): once});
        }
        Ok(Self {
            path: format!("{TRIGGERS}/{app}-help.yml"),
            yaml: to_yaml(&document)?,
            test,
        })
    }
}

fn to_yaml(document: &Value) -> Result<String, CliError> {
    yaml_serde::to_string(document).map_err(|error| CliError::unknown(error.to_string()))
}

/// Creates the directories of `path` below `root`. Returns whether the file exists.
fn prepare(root: &Path, path: &str) -> Result<bool, CliError> {
    let failed =
        |shown: &str, error: std::io::Error| CliError::unknown(format!("{shown}: {error}"));
    let symlink = |shown: &str| {
        let message = format!("{shown} must not use a symlink.");
        CliError::new("HUB_TRIGGER_UNSAFE_PATH", message)
    };
    for directory in [".paseo", TRIGGERS] {
        let target = root.join(directory);
        match fs::symlink_metadata(&target) {
            Ok(own) if own.is_symlink() => return Err(symlink(directory)),
            Ok(own) if own.is_dir() => {}
            Ok(_) => {
                let message = format!("{directory} must be a directory.");
                return Err(CliError::new("HUB_TRIGGER_DIRECTORY_INVALID", message));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                fs::create_dir(&target).map_err(|error| failed(directory, error))?;
            }
            Err(error) => return Err(failed(directory, error)),
        }
    }
    match fs::symlink_metadata(root.join(path)) {
        Ok(own) if own.is_symlink() => Err(symlink(path)),
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(failed(path, error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemon_belongs_to_one_hub() {
        let status = |state, origin: Option<&str>| HubRelationshipStatus {
            state,
            daemon_id: "it".into(),
            hub_origin: paseo_protocol::json::RequiredNullable(origin.map(str::to_owned)),
            permissions: Vec::new(),
            connected_at: paseo_protocol::json::RequiredNullable(None),
            last_error: paseo_protocol::json::RequiredNullable(None),
        };
        use HubConnectionState as State;
        let (here, there) = ("https://here.example", "https://there.example");
        for (state, origin, relation) in [
            (
                State::Connected,
                Some(here),
                Relation::Connected("it".into()),
            ),
            (State::Reconnecting, Some(here), Relation::Pending),
            (
                State::Connected,
                Some(there),
                Relation::Elsewhere(there.into()),
            ),
            (
                State::Disconnecting,
                Some(here),
                Relation::Elsewhere(here.into()),
            ),
            (State::Revoked, Some(here), Relation::None),
            (State::NotConnected, None, Relation::None),
        ] {
            assert_eq!(Relation::of(&status(state, origin), here), relation);
        }
    }

    #[test]
    fn only_repositories_on_github_have_a_name() {
        for remote in [
            "git@github.com:acme/app.git",
            "ssh://git@github.com/acme/app.git",
            "https://github.com/acme/app.git",
        ] {
            assert_eq!(github_repository(remote).as_deref(), Some("acme/app"));
        }
        for remote in ["https://gitlab.com/acme/app.git", "https://github.com/acme"] {
            assert_eq!(github_repository(remote), None);
        }
    }

    #[test]
    fn a_scaffold_is_a_whole_trigger() -> Result<(), Box<dyn std::error::Error>> {
        let agent = Agent {
            provider: "codex".into(),
            model: "gpt-5".into(),
            mode: "full-access".into(),
        };
        let scaffold = |app, slug: &str| {
            let connection = Connection {
                app,
                slug: slug.into(),
                label: String::new(),
            };
            Scaffold::new(&connection, "me", "studio", Path::new("/work"), &agent)
        };
        let slack = scaffold(App::Slack, "acme")?;
        assert_eq!(slack.path, ".paseo/triggers/slack-help.yml");
        let document: Value = yaml_serde::from_str(&slack.yaml)?;
        let filters = json!({"from_users": ["me"]});
        assert_eq!(
            document["on"],
            json!({"slack.mention": {"connection": "acme", "filters": filters}})
        );
        let run = &document["run"];
        assert_eq!(run["target"], json!({"daemon": "studio", "cwd": "/work"}));
        assert_eq!(
            run["prompt"],
            "Answer with hub.reply, then complete this request and call hub.finish_execution when \
             done.\n\n<user-prompt>\n${{ paseo.prompt }}\n</user-prompt>\n"
        );
        assert_eq!(
            run["outputs"],
            json!({"slack.reply": {"max": 1, "required": true}})
        );
        let github = scaffold(
            App::Github {
                repository: "acme/app".into(),
            },
            "acme",
        )?;
        let document: Value = yaml_serde::from_str(&github.yaml)?;
        assert_eq!(document["run"].get("outputs"), None);
        assert_eq!(
            document["on"]["github.issue_comment"]["filters"]["repo"],
            "acme/app"
        );
        Ok(())
    }
}
