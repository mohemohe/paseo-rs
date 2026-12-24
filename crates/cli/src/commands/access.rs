//! `access`: accounts, their devices, invitations and who may connect at all.
use std::path::Path;

use clap::{Arg, ArgMatches, Command};
use paseo_client::{DaemonTransport, new_request_id, parse_daemon_endpoint};
use paseo_daemon::{AccessError, OfflineAccess};
use paseo_protocol::{
    AccessAccountEntry, AccessAccountRevokeRequest, AccessAccountsListRequest,
    AccessCredentialRevokeRequest, AccessCurrentAccount, AccessInvitationCreateRequest,
    AccessInvitationRevokeRequest, AccessInvitationSummary, AccessInvitationTargetKind, AccessMode,
    AccessPolicy, AccessPolicySetRequest, AccessStatusGetRequest, DaemonPermission,
    SessionInboundMessage as Request, SessionOutboundMessage as Response,
};
use serde_json::{Value, json};

use super::agent_support::parse_duration_ms;
use crate::client::{ClientError, DEFAULT_REQUEST_TIMEOUT, DaemonClient};
use crate::home::{
    DaemonTarget, GlobalOptions, read_running_lock, resolve_connection_target, select_daemon_target,
};
use crate::output::{CliError, QuietId, print_output, print_table};

const MAX_ACCOUNT_LABEL: usize = 128;
const PASSWORD_NOTE: &str = "A daemon password also admits its holder and keeps access control on. \
    Manage it with: paseo-rs daemon set-password";

pub fn command() -> Command {
    Command::new("access")
        .about("Manage access control, accounts, devices, and invitations")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("status")
                .about("Show whether access control is on and which account you are"),
        )
        .subcommand(
            Command::new("enable").about(
                "Turn access control on: clients must be paired, invited, or know the password",
            ),
        )
        .subcommand(Command::new("disable").about(
            "Turn access control off for direct connections; the relay still requires invites",
        ))
        .subcommand(
            Command::new("require-relay-invites").about(
                "Require invites over the relay; direct connections stay as they are. One-way",
            ),
        )
        .subcommand(
            Command::new("invite")
                .about("Create a single-use invitation for a teammate or one more of your devices")
                .arg(
                    Arg::new("account")
                        .long("account")
                        .value_name("name")
                        .help("Invite a new person under this name"),
                )
                .arg(
                    Arg::new("add-device")
                        .long("add-device")
                        .value_name("accountId")
                        .help("Invite one more device onto an existing account"),
                )
                .arg(
                    Arg::new("role")
                        .long("role")
                        .value_name("role")
                        .help("Role for a new account: collaborator (default) or owner"),
                )
                .arg(
                    Arg::new("expires")
                        .long("expires")
                        .value_name("duration")
                        .help("How long the invite stays valid, e.g. 10m, 2h (default: 24h)"),
                ),
        )
        .subcommand(
            Command::new("ls").about("List accounts, their devices, and pending invitations"),
        )
        .subcommand(
            Command::new("revoke")
                .about("Revoke an account (acc_), a device (cred_), or an invitation (inv_)")
                .arg(
                    Arg::new("id")
                        .required(true)
                        .help("Account, device, or invitation id from paseo-rs access ls"),
                ),
        )
}

pub async fn run(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    match matches.subcommand() {
        Some(("status", _)) => {
            let mut control = Control::open(global).await?;
            let status = control.status().await;
            show_policy(control.close().await, status?, None)
        }
        Some(("enable", _)) => change_policy(global, Some(AccessMode::Protected), None).await,
        Some(("disable", _)) => change_policy(global, Some(AccessMode::Open), None).await,
        Some(("require-relay-invites", _)) => change_policy(global, None, Some(true)).await,
        Some(("invite", m)) => invite(m, global).await,
        Some(("ls", _)) => list(global).await,
        Some(("revoke", m)) => {
            revoke(m.get_one::<String>("id").expect("required by clap"), global).await
        }
        _ => unreachable!("clap requires a subcommand"),
    }
}

/// The accounts of a daemon that runs, or of one that is stopped, straight from its database.
enum Control {
    Online {
        client: Box<DaemonClient>,
        /// The address the daemon was reached at.
        listen: String,
    },
    Offline(Box<OfflineAccess>),
}

impl From<AccessError> for CliError {
    fn from(error: AccessError) -> Self {
        Self::new(error.code.to_ascii_uppercase(), error.message)
    }
}

fn unexpected() -> CliError {
    CliError::new("DAEMON_PROTOCOL_ERROR", "unexpected response from daemon")
}

impl Control {
    async fn open(global: &GlobalOptions) -> Result<Self, CliError> {
        let target = select_daemon_target(global, false)?;
        if let DaemonTarget::Instance { home } = &target {
            match read_running_lock(home) {
                Ok(_) => {}
                Err(error) if error.code == "DAEMON_NOT_RUNNING" => return Self::offline(home),
                Err(error) => return Err(error),
            }
        }
        let connection = resolve_connection_target(&target)?;
        let client = DaemonClient::connect(
            &connection.listen,
            &connection.client_home,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .map_err(ClientError::into_cli_error)?;
        Ok(Self::Online {
            client: Box::new(client),
            listen: connection.listen,
        })
    }

    fn offline(home: &Path) -> Result<Self, CliError> {
        OfflineAccess::open(home)
            .map(|access| Self::Offline(Box::new(access)))
            .map_err(|error| CliError::new("ACCESS_UNAVAILABLE", error))
    }

    /// Returns whether the daemon is stopped.
    async fn close(self) -> bool {
        match self {
            Self::Online { client, .. } => {
                client.close().await;
                false
            }
            Self::Offline(_) => true,
        }
    }

    async fn status(&mut self) -> Result<(AccessPolicy, AccessCurrentAccount), CliError> {
        let client = match self {
            Self::Online { client, .. } => client,
            Self::Offline(access) => return Ok(access.status()?),
        };
        let request_id = new_request_id();
        let message = Request::AccessStatusGet(Box::new(AccessStatusGetRequest {
            request_id: request_id.clone(),
        }));
        match ask(client, message, &request_id).await? {
            Response::AccessStatusGetResponse { payload } => {
                Ok((payload.policy, payload.current_account))
            }
            _ => Err(unexpected()),
        }
    }

    /// Returns how many other sessions the change ended.
    async fn set_policy(&mut self, request: AccessPolicySetRequest) -> Result<u64, CliError> {
        let client = match self {
            Self::Online { client, .. } => client,
            Self::Offline(access) => {
                access.set_policy(&request)?;
                return Ok(0);
            }
        };
        let request_id = request.request_id.clone();
        match ask(
            client,
            Request::AccessPolicySet(Box::new(request)),
            &request_id,
        )
        .await?
        {
            Response::AccessPolicySetResponse { payload } => Ok(payload.disconnected_session_count),
            _ => Err(unexpected()),
        }
    }

    async fn create_invitation(
        &mut self,
        request: AccessInvitationCreateRequest,
    ) -> Result<(AccessInvitationSummary, String), CliError> {
        let client = match self {
            Self::Online { client, .. } => client,
            Self::Offline(access) => return Ok(access.create_invitation(request)?),
        };
        let request_id = request.request_id.clone();
        let message = Request::AccessInvitationCreate(Box::new(request));
        match ask(client, message, &request_id).await? {
            Response::AccessInvitationCreateResponse { payload } => {
                Ok((payload.invitation, payload.token))
            }
            _ => Err(unexpected()),
        }
    }

    async fn list(
        &mut self,
    ) -> Result<(Vec<AccessAccountEntry>, Vec<AccessInvitationSummary>), CliError> {
        let client = match self {
            Self::Online { client, .. } => client,
            Self::Offline(access) => return Ok(access.list()?),
        };
        let request_id = new_request_id();
        let message = Request::AccessAccountsList(Box::new(AccessAccountsListRequest {
            request_id: request_id.clone(),
            observe: None,
        }));
        match ask(client, message, &request_id).await? {
            Response::AccessAccountsListResponse { payload } => {
                Ok((payload.accounts, payload.invitations.unwrap_or_default()))
            }
            _ => Err(unexpected()),
        }
    }

    /// `false` when there was nothing to revoke.
    async fn revoke(&mut self, kind: &str, id: &str) -> Result<bool, CliError> {
        let client = match self {
            Self::Online { client, .. } => client,
            Self::Offline(access) => {
                return Ok(match kind {
                    "account" => access.revoke_account(id)?,
                    "credential" => access.revoke_credential(id)?,
                    _ => access.revoke_invitation(id)?,
                });
            }
        };
        let request_id = new_request_id();
        let message = match kind {
            "account" => Request::AccessAccountRevoke(Box::new(AccessAccountRevokeRequest {
                request_id: request_id.clone(),
                account_id: id.to_owned(),
            })),
            "credential" => {
                Request::AccessCredentialRevoke(Box::new(AccessCredentialRevokeRequest {
                    request_id: request_id.clone(),
                    credential_id: id.to_owned(),
                }))
            }
            _ => Request::AccessInvitationRevoke(Box::new(AccessInvitationRevokeRequest {
                request_id: request_id.clone(),
                invitation_id: id.to_owned(),
            })),
        };
        match ask(client, message, &request_id).await? {
            Response::AccessAccountRevokeResponse { payload } => Ok(payload.revoked),
            Response::AccessCredentialRevokeResponse { payload } => Ok(payload.revoked),
            Response::AccessInvitationRevokeResponse { payload } => Ok(payload.revoked),
            _ => Err(unexpected()),
        }
    }
}

async fn ask(
    client: &mut DaemonClient,
    message: Request,
    request_id: &str,
) -> Result<Response, CliError> {
    client.request(message, request_id).await.map_err(|error| {
        let mut error = error.into_cli_error();
        error.code = error.code.to_ascii_uppercase();
        error
    })
}

fn show_policy(
    offline: bool,
    (policy, account): (AccessPolicy, AccessCurrentAccount),
    disconnected: Option<u64>,
) -> Result<(), CliError> {
    let mut view = json!({
        "mode": policy.mode,
        "relayRequiresAuth": policy.relay_requires_auth,
        "updatedAt": policy.updated_at,
        "account": {"id": account.id, "service": account.service, "label": account.label},
        "offline": offline,
    });
    if let Some(count) = disconnected {
        view["disconnectedSessionCount"] = json!(count);
    }
    print_output(&view, QuietId::Field("mode"), || {
        let mode = match policy.mode {
            AccessMode::Protected => "on (clients must be paired devices or hold an invitation)",
            AccessMode::Open if policy.relay_requires_auth => {
                "off for direct connections, the relay requires an invitation"
            }
            AccessMode::Open => "off (no pairing required)",
        };
        println!("Access control: {mode}");
        println!("Account:        {} ({})", account.label, account.id);
        println!(
            "Daemon:         {}",
            if offline {
                "stopped, editing paseo.db directly; the next start picks this up"
            } else {
                "running"
            }
        );
        println!("{PASSWORD_NOTE}");
        if let Some(count) = disconnected.filter(|count| *count > 0) {
            println!("Disconnected {count} other session(s).");
        }
    })
}

async fn change_policy(
    global: &GlobalOptions,
    mode: Option<AccessMode>,
    relay_requires_auth: Option<bool>,
) -> Result<(), CliError> {
    let mut control = Control::open(global).await?;
    let request = AccessPolicySetRequest {
        request_id: new_request_id(),
        mode,
        relay_requires_auth,
    };
    let changed = async {
        let count = control.set_policy(request).await?;
        Ok::<_, CliError>((control.status().await?, count))
    }
    .await;
    let offline = control.close().await;
    let (status, count) = changed?;
    show_policy(offline, status, Some(count))
}

fn invalid(message: impl Into<String>) -> CliError {
    CliError::new("INVALID_OPTIONS", message)
}

/// What a role stands for (upstream `ACCESS_PERMISSION_PRESETS`).
fn role_permissions(role: &str) -> Result<Vec<DaemonPermission>, CliError> {
    let mut permissions = DaemonPermission::ALL.to_vec();
    match role {
        "owner" => {}
        "collaborator" => permissions.retain(|permission| {
            !matches!(
                permission,
                DaemonPermission::DaemonManage
                    | DaemonPermission::AccessManage
                    | DaemonPermission::TunnelManage
            )
        }),
        _ => {
            return Err(invalid(format!(
                "--role must be owner or collaborator, not {role}."
            )));
        }
    }
    Ok(permissions)
}

/// The link that connects with the token. An address only this machine can reach gets none.
fn invite_link(listen: &str, token: &str) -> Option<String> {
    let endpoint = parse_daemon_endpoint(listen).ok()?;
    let DaemonTransport::Tcp {
        authority,
        path,
        tls,
    } = endpoint.transport
    else {
        return None;
    };
    if endpoint.local || path != "/ws" {
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => (host, port),
        _ => (authority.as_str(), if tls { "443" } else { "80" }),
    };
    if matches!(host, "0.0.0.0" | "[::]") {
        return None;
    }
    let ssl = if tls { "ssl=true&" } else { "" };
    Some(format!("tcp://{host}:{port}?{ssl}invite={token}"))
}

async fn invite(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let option = |name: &str| matches.get_one::<String>(name).map(|value| value.trim());
    let label = option("account").filter(|label| !label.is_empty());
    let device_of = option("add-device").filter(|id| !id.is_empty());
    if label.is_some() == device_of.is_some() {
        return Err(invalid(
            "Pass exactly one of --account <name> or --add-device <accountId>.",
        ));
    }
    if device_of.is_some() && option("role").is_some() {
        return Err(invalid(
            "--role applies to a new account; --add-device keeps the account's role.",
        ));
    }
    if label.is_some_and(|label| label.encode_utf16().count() > MAX_ACCOUNT_LABEL) {
        return Err(invalid(format!(
            "The account name must be {MAX_ACCOUNT_LABEL} characters or fewer."
        )));
    }
    let role = option("role").unwrap_or("collaborator");
    let permissions = role_permissions(role)?;
    let expires_in_ms = option("expires")
        .map(|raw| parse_duration_ms(raw).map_err(invalid))
        .transpose()?;

    let mut control = Control::open(global).await?;
    let request = AccessInvitationCreateRequest {
        request_id: new_request_id(),
        target_kind: if device_of.is_some() {
            AccessInvitationTargetKind::ExistingAccount
        } else {
            AccessInvitationTargetKind::NewAccount
        },
        target_account_id: device_of.map(str::to_owned),
        target_label: label.map(str::to_owned),
        target_permissions: label.map(|_| permissions),
        expires_in_ms,
    };
    let created = control.create_invitation(request).await;
    let listen = match &control {
        Control::Online { listen, .. } => Some(listen.clone()),
        Control::Offline(_) => None,
    };
    let offline = control.close().await;
    let (invitation, token) = created?;
    let link = listen.and_then(|listen| invite_link(&listen, &token));
    let target = match (label, device_of) {
        (Some(label), _) => json!({"kind": "new_account", "label": label, "role": role}),
        (_, id) => json!({"kind": "existing_account", "accountId": id}),
    };
    let mut links = serde_json::Map::new();
    if let Some(link) = &link {
        links.insert("direct".into(), json!(link));
    }
    let view = json!({
        "invitationId": invitation.id,
        "token": token,
        "expiresAt": invitation.expires_at,
        "target": target,
        "links": links,
        "offline": offline,
    });
    print_output(&view, QuietId::Field("token"), || {
        match (label, device_of) {
            (Some(label), _) => println!("Invitation for {label} ({role})"),
            (_, id) => println!("Invitation for a new device for {}", id.unwrap_or_default()),
        }
        println!("  Single use, expires {}\n", invitation.expires_at);
        println!("Token:  {token}");
        match &link {
            Some(link) => println!("Direct: paseo-rs --host '{link}' ls"),
            None => println!(
                "\nNo shareable address found. Expose the daemon's TCP port, then append\n\
                 ?invite=<token> to the address you share."
            ),
        }
    })
}

async fn list(global: &GlobalOptions) -> Result<(), CliError> {
    let mut control = Control::open(global).await?;
    let listed = control.list().await;
    control.close().await;
    let (accounts, invitations) = listed?;
    let view = json!({
        "accounts": accounts.iter().map(|account| {
            let devices = account.credentials.iter().flatten().map(|device| json!({
                "id": device.id,
                "label": device.label,
                "clientType": device.client_type,
                "lastUsedAt": device.last_used_at,
            }));
            json!({
                "id": account.id,
                "label": account.label,
                "service": account.service,
                "devices": devices.collect::<Vec<Value>>(),
            })
        }).collect::<Vec<Value>>(),
        "invitations": invitations.iter().map(|invitation| json!({
            "id": invitation.id,
            "kind": invitation.target_kind,
            "target": invited(invitation),
            "expiresAt": invitation.expires_at,
        })).collect::<Vec<Value>>(),
    });
    let ids = accounts.iter().map(|account| account.id.clone()).collect();
    print_output(&view, QuietId::Values(ids), || {
        let table = |headers: &[&str], rows: Vec<Vec<String>>| {
            let headers: Vec<_> = headers.iter().map(|header| (*header, 0)).collect();
            print_table(&headers, &rows);
        };
        let kind = |account: &AccessAccountEntry| match account.id.as_str() {
            "owner" => "owner",
            _ if account.service => "service",
            _ => "user",
        };
        table(
            &["ACCOUNT", "NAME", "TYPE", "DEVICES"],
            accounts
                .iter()
                .map(|account| {
                    let devices = account.credentials.as_ref().map_or(0, Vec::len);
                    vec![
                        account.id.clone(),
                        account.label.clone(),
                        kind(account).to_owned(),
                        devices.to_string(),
                    ]
                })
                .collect(),
        );
        let devices: Vec<_> = accounts
            .iter()
            .flat_map(|account| {
                account.credentials.iter().flatten().map(|device| {
                    vec![
                        device.id.clone(),
                        account.label.clone(),
                        device.label.clone(),
                        device.client_type.clone(),
                        device.last_used_at.clone(),
                    ]
                })
            })
            .collect();
        if !devices.is_empty() {
            println!();
            table(
                &["DEVICE", "ACCOUNT", "NAME", "CLIENT", "LAST USED"],
                devices,
            );
        }
        if !invitations.is_empty() {
            println!();
            let rows = invitations.iter().map(|invitation| {
                vec![
                    invitation.id.clone(),
                    invited(invitation).to_owned(),
                    invitation.expires_at.clone(),
                ]
            });
            table(&["INVITATION", "FOR", "EXPIRES"], rows.collect());
        }
    })
}

fn invited(invitation: &AccessInvitationSummary) -> &str {
    invitation
        .target_label
        .0
        .as_deref()
        .or(invitation.target_account_id.0.as_deref())
        .unwrap_or("(unnamed)")
}

async fn revoke(id: &str, global: &GlobalOptions) -> Result<(), CliError> {
    let kind = match id.split_once('_') {
        _ if id == "owner" => "account",
        Some(("acc", _)) => "account",
        Some(("cred", _)) => "credential",
        Some(("inv", _)) => "invitation",
        _ => {
            return Err(
                CliError::new("INVALID_ID", format!("Cannot tell what \"{id}\" is")).with_details(
                    "Use an account id (acc_...), device id (cred_...), or invitation id (inv_...) \
                     from paseo-rs access ls.",
                ),
            );
        }
    };
    let mut control = Control::open(global).await?;
    let revoked = control.revoke(kind, id).await;
    control.close().await;
    if !revoked? {
        return Err(CliError::new("NOT_FOUND", format!("No active {kind} {id}"))
            .with_details("List what exists with: paseo-rs access ls"));
    }
    let view = json!({"id": id, "kind": kind, "revoked": true});
    print_output(&view, QuietId::Field("id"), || {
        println!("Revoked {kind} {id}.")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_address_others_can_reach_gets_a_link() {
        let link = |listen: &str| invite_link(listen, "paseo_inv_x");
        assert_eq!(
            link("192.168.1.4:6767").as_deref(),
            Some("tcp://192.168.1.4:6767?invite=paseo_inv_x")
        );
        assert_eq!(
            link("wss://daemon.example").as_deref(),
            Some("tcp://daemon.example:443?ssl=true&invite=paseo_inv_x")
        );
        assert_eq!(
            link("tcp://[2001:db8::1]:6767").as_deref(),
            Some("tcp://[2001:db8::1]:6767?invite=paseo_inv_x")
        );
        for hidden in [
            "127.0.0.1:6767",
            "localhost:6767",
            "0.0.0.0:6767",
            "[::]:6767",
            "/tmp/paseo.sock",
            "ssh://host",
            "wss://daemon.example/behind/a/proxy",
        ] {
            assert_eq!(link(hidden), None, "{hidden}");
        }
        let endpoint = parse_daemon_endpoint(&link("192.168.1.4:6767").unwrap()).unwrap();
        assert_eq!(endpoint.invite.as_deref(), Some("paseo_inv_x"));
    }
}
