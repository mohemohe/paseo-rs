//! `paseo-rs hub`: the login of the CLI at a Paseo Hub, and the relationship of a daemon with
//! one (upstream `packages/cli/src/commands/hub`).
mod api;
mod credentials;
mod deploy;
mod init;
mod prompts;
mod run;

use std::io::{self, IsTerminal as _};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_core::since::parse_since;
use paseo_protocol::hub::{
    HubConnectRequest, HubConnectionState, HubDisconnectRequest, HubGetStatusRequest,
    HubPermissionsUpdateRequest, HubRelationshipStatus,
};
use paseo_protocol::{DaemonPermission, SessionInboundMessage, SessionOutboundMessage};
use serde_json::{Value, json};

use crate::client::{ClientError, DaemonClient, new_request_id};
use crate::home::{GlobalOptions, env_var_raw};
use crate::output::{CliError, QuietId, print_output, print_table};

use api::{Organization, Poll};
use credentials::{Credentials, Login, normalize_origin};
use prompts::{Prompts, can_ask};

const DEFAULT_ORIGIN: &str = "https://hub.paseo.sh";
const RESOLUTION: &str = "Hub origin precedence: command origin/--hub, PASEO_HUB_URL, active \
    stored login, then https://hub.paseo.sh.\nCredential precedence: --api-key, PASEO_HUB_API_KEY, then \
    a stored login for the exact resolved origin.";

const RUN_EXAMPLES: &str = "Examples:
  paseo-rs hub run triage
  paseo-rs hub run deploy -i environment=staging \"ship the hotfix\"
  RUN_ID=$(paseo-rs hub run triage --prompt-file report.md --quiet)";

pub fn command() -> Command {
    let origin = || {
        Arg::new("origin")
            .value_name("origin")
            .help("Paseo Hub origin")
    };
    let flag = |name: &'static str, help: &'static str| {
        Arg::new(name)
            .long(name)
            .action(ArgAction::SetTrue)
            .help(help)
    };
    let api_key = || {
        Arg::new("api-key")
            .long("api-key")
            .value_name("secret")
            .help("Organization API key")
    };
    let hub = || {
        Arg::new("hub")
            .long("hub")
            .value_name("origin")
            .help("Paseo Hub origin")
    };
    let project = |help: &'static str| {
        Arg::new("project")
            .short('p')
            .long("project")
            .value_name("slug")
            .help(help)
    };
    let permission = |name: &'static str| {
        let argument = Arg::new("permission")
            .value_name("permission")
            .required(true)
            .help("Daemon permission");
        Command::new(name).arg(argument.value_parser(parse_permission))
    };
    Command::new("hub")
        .about("Manage Paseo Hub")
        .after_help(RESOLUTION)
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("login")
                .about("Log in to a Paseo Hub for CLI access")
                .after_help(RESOLUTION)
                .arg(origin()),
        )
        .subcommand(
            Command::new("connect")
                .about("Enroll this daemon with a Paseo Hub")
                .after_help(RESOLUTION)
                .arg(origin())
                .arg(api_key())
                .arg(
                    Arg::new("permission")
                        .long("permission")
                        .value_name("permission")
                        .num_args(1..)
                        .action(ArgAction::Append)
                        .value_parser(parse_permission)
                        .help("Grant daemon permission during connection"),
                ),
        )
        .subcommand(
            Command::new("init").about("Create and optionally deploy a safe starter Hub trigger"),
        )
        .subcommand(
            Command::new("projects")
                .about("List projects for the authenticated Hub organization")
                .after_help(RESOLUTION)
                .args([hub(), api_key()]),
        )
        .subcommand(
            Command::new("export")
                .about("Export active Hub triggers as one YAML file per trigger")
                .after_help(RESOLUTION)
                .arg(
                    Arg::new("directory")
                        .value_name("directory")
                        .default_value(deploy::TRIGGERS)
                        .help("Destination directory"),
                )
                .args([hub(), api_key()])
                .arg(flag(
                    "force",
                    "Replace trigger files with different contents",
                )),
        )
        .subcommand(
            Command::new("deploy")
                .about("Deploy .paseo organization triggers or a legacy project bundle")
                .after_help(RESOLUTION)
                .arg(project("Deploy a legacy bundle to this project slug"))
                .args([hub(), api_key()])
                .arg(flag("dry-run", "Validate without installing or activating")),
        )
        .subcommand(
            Command::new("run")
                .about("Run a manual trigger")
                .after_help(format!("{RUN_EXAMPLES}\n\n{RESOLUTION}"))
                .arg(
                    Arg::new("trigger")
                        .value_name("trigger")
                        .help("Trigger name. Omit in a terminal to pick one"),
                )
                .arg(
                    Arg::new("prompt")
                        .value_name("prompt")
                        .help("Text the trigger receives as ${{ paseo.prompt }}"),
                )
                .arg(
                    Arg::new("input")
                        .short('i')
                        .long("input")
                        .value_name("name=value")
                        .action(ArgAction::Append)
                        .help("Set a declared input (repeatable)"),
                )
                .arg(
                    Arg::new("prompt-file")
                        .long("prompt-file")
                        .value_name("path")
                        .help("Read the prompt from a UTF-8 text file"),
                )
                .arg(
                    Arg::new("actor")
                        .long("actor")
                        .value_name("name")
                        .default_value(run::DEFAULT_ACTOR)
                        .help("Name checked against filters.from_users"),
                )
                .arg(
                    Arg::new("delivery-key")
                        .long("delivery-key")
                        .value_name("key")
                        .help("Reuse on retry to avoid starting a second run"),
                )
                .arg(project("Run a trigger from a legacy project bundle"))
                .args([hub(), api_key()]),
        )
        .subcommand(Command::new("status").about("Show the Hub this daemon is connected to"))
        .subcommand(
            Command::new("disconnect")
                .about("End the relationship of this daemon with its Hub")
                .arg(flag(
                    "force",
                    "Remove local authority without notifying the Hub",
                )),
        )
        .subcommand(
            Command::new("permissions")
                .about("Manage this Hub's daemon permissions")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(Command::new("list").about("List what the Hub may do"))
                .subcommand(permission("grant").about("Let the Hub do more"))
                .subcommand(permission("revoke").about("Let the Hub do less")),
        )
        .subcommand(
            Command::new("logout")
                .about("Remove the active stored Hub CLI login")
                .arg(flag(
                    "disconnect-daemon",
                    "Also disconnect a daemon related to the same Hub",
                ))
                .arg(flag(
                    "force",
                    "Remove daemon authority without notifying the Hub",
                )),
        )
}

fn parse_permission(name: &str) -> Result<DaemonPermission, String> {
    serde_json::from_value(json!(name)).map_err(|_| {
        let known = DaemonPermission::ALL.map(permission_name);
        format!("expected one of {}", known.join(", "))
    })
}

fn permission_name(permission: DaemonPermission) -> String {
    let name = json!(permission);
    name.as_str().unwrap_or_default().to_owned()
}

/// A connection to a daemon that can have a Hub.
struct Daemon(DaemonClient);

impl Daemon {
    async fn connect(global: &GlobalOptions) -> Result<Self, CliError> {
        let client = super::connect(global).await?;
        let features = client.server_info().features.as_ref();
        let supported = features.and_then(|features| features.get("hubRelationship"));
        if supported != Some(&Value::Bool(true)) {
            client.close().await;
            return Err(CliError::new(
                "UNSUPPORTED_HOST",
                "Update the host to use Hub relationship management.",
            ));
        }
        Ok(Self(client))
    }

    async fn request(
        &mut self,
        message: impl FnOnce(String) -> SessionInboundMessage,
    ) -> Result<(HubRelationshipStatus, Option<String>), CliError> {
        let id = new_request_id();
        let response = self.0.request(message(id.clone()), &id).await;
        match response.map_err(ClientError::into_cli_error)? {
            SessionOutboundMessage::HubConnectResponse { payload }
            | SessionOutboundMessage::HubGetStatusResponse { payload }
            | SessionOutboundMessage::HubPermissionsUpdateResponse { payload } => {
                Ok((payload.status, None))
            }
            SessionOutboundMessage::HubDisconnectResponse { payload } => {
                Ok((payload.status, payload.warning))
            }
            _ => Err(CliError::new(
                "DAEMON_PROTOCOL_ERROR",
                "unexpected response to hub.management.daemon",
            )),
        }
    }

    async fn status(&mut self) -> Result<HubRelationshipStatus, CliError> {
        let status = |request_id| {
            SessionInboundMessage::HubGetStatus(Box::new(HubGetStatusRequest { request_id }))
        };
        Ok(self.request(status).await?.0)
    }

    async fn disconnect(
        &mut self,
        force: bool,
    ) -> Result<(HubRelationshipStatus, Option<String>), CliError> {
        self.request(|request_id| {
            SessionInboundMessage::HubDisconnect(Box::new(HubDisconnectRequest {
                request_id,
                force: Some(force),
            }))
        })
        .await
    }
}

/// Tells a person what happens; the result goes to stdout.
fn progress(global: &GlobalOptions, message: &str) {
    if !global.output.structured() {
        eprintln!("{message}");
    }
}

/// The Hub a command talks to, and the credential for it.
struct Authority {
    origin: String,
    /// Named for this command rather than stored.
    api_key: Option<String>,
    credentials: Credentials,
}

impl Authority {
    fn resolve(args: &ArgMatches, global: &GlobalOptions) -> Result<Self, CliError> {
        let named = |id: &str| args.try_get_one::<String>(id).ok().flatten().cloned();
        let credentials = Credentials::new(global);
        let origin = named("origin").or_else(|| named("hub"));
        let origin = match origin.or_else(|| env_var_raw("PASEO_HUB_URL")) {
            Some(origin) => origin,
            None => credentials
                .active()?
                .map_or_else(|| DEFAULT_ORIGIN.to_owned(), |login| login.origin),
        };
        Ok(Self {
            api_key: named("api-key"),
            ..Self::of(normalize_origin(&origin)?, credentials)
        })
    }

    fn of(origin: String, credentials: Credentials) -> Self {
        Self {
            origin,
            api_key: None,
            credentials,
        }
    }

    fn credential(&self) -> Result<String, CliError> {
        let named = self.api_key.clone();
        if let Some(api_key) = named.or_else(|| env_var_raw("PASEO_HUB_API_KEY")) {
            return Ok(api_key);
        }
        let origin = &self.origin;
        let login = self.credentials.get(origin)?.ok_or_else(|| {
            CliError::new(
                "HUB_API_KEY_REQUIRED",
                format!(
                    "No stored Hub login matches {origin}. Run `paseo-rs hub login {origin}`, \
                     pass --api-key <secret>, or set PASEO_HUB_API_KEY."
                ),
            )
        })?;
        Ok(login.credential)
    }

    fn organization<'a>(&'a self, api_key: &'a str) -> Organization<'a> {
        Organization {
            origin: &self.origin,
            api_key,
        }
    }
}

pub async fn run(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let (name, args) = matches.subcommand().expect("clap requires a subcommand");
    match name {
        "login" => login(args, global).await,
        "logout" => logout(args, global).await,
        "connect" => connect(args, global).await,
        "init" => init::init(global).await,
        "projects" => projects(args, global).await,
        "export" => deploy::export(args, global).await,
        "deploy" => deploy::deploy(args, global).await,
        "run" => run::run(args, global).await,
        _ => {
            let mut daemon = Daemon::connect(global).await?;
            let result = manage(&mut daemon, name, args, global).await;
            daemon.0.close().await;
            match result? {
                Shown::Status(status, warning) => print_status(&status, warning.as_deref()),
                Shown::Permissions(permissions) => print_permissions(&permissions),
            }
        }
    }
}

async fn login(args: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let Authority {
        origin,
        credentials,
        ..
    } = Authority::resolve(args, global)?;
    progress(global, &format!("Logging in to {origin}"));
    let credential = authorize(&origin).await?;
    credentials.save(Login {
        origin: origin.clone(),
        credential,
    })?;
    progress(global, "Logged in");
    if can_ask(global) {
        Box::pin(init::after_login(global, &origin)).await?;
    }
    let data = json!({"origin": origin, "status": "logged_in"});
    print_output(&data, QuietId::Field("origin"), || {
        let row = vec![origin.clone(), "logged_in".to_owned()];
        print_table(&[("HUB", 0), ("STATUS", 0)], &[row]);
    })
}

/// Waits until a person approves the login on the pages of the Hub.
async fn authorize(origin: &str) -> Result<String, CliError> {
    let expired = || CliError::unknown("Hub CLI login expired");
    let started = api::start_authorization(origin).await?;
    let page = &started.verification_uri_complete;
    eprintln!(
        "Open {page} to approve CLI login (code: {})",
        started.user_code
    );
    if io::stderr().is_terminal() {
        let _ = super::auth::open_browser(page);
    }
    let expires_at = parse_since(&started.expires_at).ok_or_else(expired)?;
    let remaining = || {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        let left = Duration::from_millis(expires_at.try_into().ok()?).checked_sub(now)?;
        (!left.is_zero()).then_some(left)
    };
    let mut interval = started.interval;
    loop {
        let left = remaining().ok_or_else(expired)?;
        tokio::time::sleep(Duration::from_secs(interval).min(left)).await;
        let left = remaining().ok_or_else(expired)?;
        match api::poll_authorization(origin, &started.device_code, left).await? {
            Poll::Authorized { credential } => return Ok(credential),
            Poll::Pending { interval: next } | Poll::SlowDown { interval: next } => interval = next,
            Poll::RetryLater => {}
            Poll::Denied => return Err(CliError::unknown("Hub CLI login was denied")),
            Poll::Expired => return Err(expired()),
            Poll::Disclosed => {
                return Err(CliError::unknown("Hub CLI login was already completed"));
            }
        }
    }
}

async fn connect(args: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let authority = Authority::resolve(args, global)?;
    let permissions = args.get_many::<DaemonPermission>("permission");
    let permissions = permissions.into_iter().flatten().copied().collect();
    let status = connect_daemon(global, &authority, permissions).await?;
    print_status(&status, None)
}

async fn connect_daemon(
    global: &GlobalOptions,
    authority: &Authority,
    permissions: Vec<DaemonPermission>,
) -> Result<HubRelationshipStatus, CliError> {
    let origin = &authority.origin;
    progress(global, &format!("Connecting this daemon to {origin}"));
    let api_key = authority.credential()?;
    let token = authority.organization(&api_key).enrollment_token().await?;
    let mut daemon = Daemon::connect(global).await?;
    let result = enroll(&mut daemon, origin.clone(), token, permissions).await;
    daemon.0.close().await;
    result
}

async fn projects(args: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let authority = Authority::resolve(args, global)?;
    let origin = &authority.origin;
    progress(global, &format!("Listing projects from {origin}"));
    let api_key = authority.credential()?;
    let projects = authority.organization(&api_key).projects().await?;
    let data = json!({"origin": origin, "projects": projects});
    print_output(&data, QuietId::Field("origin"), || {
        let rows: Vec<_> = projects
            .into_iter()
            .map(|project| vec![project.slug, project.name, project.id, origin.clone()])
            .collect();
        print_table(&["SLUG", "NAME", "ID", "HUB"].map(|name| (name, 0)), &rows);
    })
}

async fn enroll(
    daemon: &mut Daemon,
    hub_url: String,
    token: String,
    permissions: Vec<DaemonPermission>,
) -> Result<HubRelationshipStatus, CliError> {
    let wanted = permissions.clone();
    let (status, _) = daemon
        .request(|request_id| {
            SessionInboundMessage::HubConnect(Box::new(HubConnectRequest {
                request_id,
                hub_url,
                token,
                permissions,
            }))
        })
        .await?;
    let granted = &status.permissions;
    let honored = wanted.iter().all(|own| granted.contains(own))
        && granted.iter().all(|own| wanted.contains(own));
    if status.hub_origin.0.is_some() && !honored {
        let _ = daemon.disconnect(false).await;
        return Err(CliError::unknown(
            "The daemon did not honor the requested Hub access. Update Paseo before connecting it.",
        ));
    }
    Ok(status)
}

enum Shown {
    Status(HubRelationshipStatus, Option<String>),
    Permissions(Vec<DaemonPermission>),
}

async fn manage(
    daemon: &mut Daemon,
    name: &str,
    args: &ArgMatches,
    global: &GlobalOptions,
) -> Result<Shown, CliError> {
    let current = daemon.status().await?;
    match (name, args.subcommand()) {
        ("disconnect", _) => {
            if let Some(origin) = &current.hub_origin.0 {
                progress(global, &format!("Disconnecting this daemon from {origin}"));
            }
            let (status, warning) = daemon.disconnect(args.get_flag("force")).await?;
            Ok(Shown::Status(status, warning))
        }
        ("permissions", Some((change, args))) => {
            let state = current.state;
            let connected = matches!(
                state,
                HubConnectionState::Connected | HubConnectionState::Reconnecting
            );
            if !connected || current.hub_origin.0.is_none() {
                let message = "This daemon is not connected to a Hub";
                return Err(CliError::unknown(message));
            }
            if change == "list" {
                return Ok(Shown::Permissions(current.permissions));
            }
            let permission = *args
                .get_one::<DaemonPermission>("permission")
                .expect("clap requires a permission");
            let (grant, revoke) = match change {
                "grant" => (vec![permission], Vec::new()),
                _ => (Vec::new(), vec![permission]),
            };
            let (done, to) = match change {
                "grant" => ("Granted", "to"),
                _ => ("Revoked", "from"),
            };
            let update = |request_id| {
                SessionInboundMessage::HubPermissionsUpdate(Box::new(HubPermissionsUpdateRequest {
                    request_id,
                    grant,
                    revoke,
                }))
            };
            let (status, _) = daemon.request(update).await?;
            let hub = status.hub_origin.0.as_deref().unwrap_or_default();
            let permission = permission_name(permission);
            progress(global, &format!("{done} {permission} {to} {hub}"));
            Ok(Shown::Status(status, None))
        }
        _ => Ok(Shown::Status(current, None)),
    }
}

fn print_status(status: &HubRelationshipStatus, warning: Option<&str>) -> Result<(), CliError> {
    let names = status.permissions.iter().copied().map(permission_name);
    let mut row = json!({
        "state": status.state,
        "daemonId": status.daemon_id.0,
        "hub": status.hub_origin.0,
        "permissions": names.collect::<Vec<_>>().join(", "),
        "connectedAt": status.connected_at.0,
        "error": status.last_error.0,
    });
    if let Some(warning) = warning {
        row["warning"] = json!(warning);
    }
    let columns = [
        ("STATE", "state"),
        ("HUB", "hub"),
        ("DAEMON", "daemonId"),
        ("PERMISSIONS", "permissions"),
        ("CONNECTED", "connectedAt"),
        ("ERROR", "error"),
        ("WARNING", "warning"),
    ];
    print_rows(&json!([row]), "state", &columns)
}

fn print_permissions(permissions: &[DaemonPermission]) -> Result<(), CliError> {
    let rows: Vec<_> = permissions
        .iter()
        .map(|permission| {
            let name = permission_name(*permission);
            let description = match permission {
                DaemonPermission::HubExecute => "Run agents for Hub automations",
                _ => &name,
            };
            json!({"permission": name, "description": description})
        })
        .collect();
    let columns = [("PERMISSION", "permission"), ("DESCRIPTION", "description")];
    print_rows(&json!(rows), "permission", &columns)
}

/// Prints a row or a list of them. `id` is what `--quiet` prints of each.
fn print_rows(rows: &Value, id: &str, columns: &[(&str, &str)]) -> Result<(), CliError> {
    print_output(rows, QuietId::Field(id), || {
        let headers: Vec<_> = columns.iter().map(|(header, _)| (*header, 0)).collect();
        let cell = |value: &Value| match value {
            Value::Null => String::new(),
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        let cells = |row: &Value| columns.iter().map(|(_, key)| cell(&row[key])).collect();
        let rows = match rows {
            Value::Array(rows) => rows.as_slice(),
            row => std::slice::from_ref(row),
        };
        print_table(&headers, &rows.iter().map(cells).collect::<Vec<_>>());
    })
}

async fn logout(args: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let credentials = Credentials::new(global);
    let Some(Login { origin, .. }) = credentials.active()? else {
        return print_logout(None, false, None);
    };
    progress(global, &format!("Logging out of {origin}"));
    let asked = args.get_flag("disconnect-daemon");
    let may_ask = can_ask(global);
    let mut left = None;
    if asked || may_ask {
        let mut daemon = Daemon::connect(global).await?;
        let disconnected = async {
            let related = daemon.status().await?.hub_origin.0.as_ref() == Some(&origin);
            if !related || !(asked || confirm(&origin)) {
                return Ok(None);
            }
            progress(global, &format!("Disconnecting this daemon from {origin}"));
            daemon.disconnect(args.get_flag("force")).await.map(Some)
        }
        .await;
        daemon.0.close().await;
        // The login stays if the daemon does, so that logging out can be tried again.
        left = disconnected?;
    }
    credentials.logout_active()?;
    let disconnected = left
        .as_ref()
        .is_some_and(|(status, _)| status.state == HubConnectionState::NotConnected);
    let warning = left.and_then(|(_, warning)| warning);
    print_logout(Some(&origin), disconnected, warning.as_deref())
}

fn confirm(origin: &str) -> bool {
    let question = format!("Disconnect this daemon from {origin}?");
    let answer = Prompts::terminal().confirm(&question, false);
    answer.unwrap_or(false)
}

fn print_logout(
    origin: Option<&str>,
    disconnected: bool,
    warning: Option<&str>,
) -> Result<(), CliError> {
    let status = origin.map_or("not_logged_in", |_| "logged_out");
    let mut data = json!({"origin": origin, "status": status, "daemonDisconnected": disconnected});
    if let Some(warning) = warning {
        data["warning"] = json!(warning);
    }
    print_output(&data, QuietId::Field("status"), || {
        let headers = ["HUB", "STATUS", "DAEMON DISCONNECTED", "WARNING"];
        let text = |text: Option<&str>| text.unwrap_or_default().to_owned();
        let row = vec![
            text(origin),
            status.to_owned(),
            disconnected.to_string(),
            text(warning),
        ];
        print_table(&headers.map(|header| (header, 0)), &[row]);
    })
}
