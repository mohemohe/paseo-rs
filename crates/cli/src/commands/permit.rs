use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_protocol::{
    AgentDirectoryFilter, AgentPermissionRequest, AgentPermissionResponse, AgentSort, AgentSortKey,
    FetchAgentsRequestPayload, NonEmptyString, OptionalNullable, PageLimit, PageRequest,
    SessionInboundMessage, SessionOutboundMessage, SortDirection,
};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

use crate::client::{ClientError, DEFAULT_REQUEST_TIMEOUT, DaemonClient, new_request_id};
use crate::home::{GlobalOptions, resolve_connection_target, select_daemon_target};
use crate::output::{CliError, QuietId, TableStyle, print_output, print_styled_table, print_table};

pub fn command() -> Command {
    let action = |name: &'static str, verb: &str| {
        Command::new(name)
            .about(format!("{verb} a permission request"))
            .arg(
                Arg::new("agent")
                    .required(true)
                    .help("Agent ID (or prefix)"),
            )
            .arg(Arg::new("req_id").help("Permission request ID (optional if --all)"))
            .arg(
                Arg::new("all")
                    .long("all")
                    .action(ArgAction::SetTrue)
                    .help(format!("{verb} all pending permissions for this agent")),
            )
    };
    Command::new("permit")
        .about("Manage permission requests")
        .subcommand_required(true)
        .subcommand(Command::new("ls").about("List all pending permissions"))
        .subcommand(
            action("allow", "Allow").arg(
                Arg::new("input")
                    .long("input")
                    .value_name("json")
                    .help("Modified input parameters (JSON)"),
            ),
        )
        .subcommand(
            action("deny", "Deny")
                .arg(
                    Arg::new("message")
                        .long("message")
                        .value_name("msg")
                        .help("Denial reason message"),
                )
                .arg(
                    Arg::new("interrupt")
                        .long("interrupt")
                        .action(ArgAction::SetTrue)
                        .help("Stop agent after denial"),
                ),
        )
}

async fn connect(global: &GlobalOptions) -> Result<DaemonClient, CliError> {
    let target = resolve_connection_target(&select_daemon_target(global, false)?)?;
    DaemonClient::connect(&target.listen, &target.client_home, DEFAULT_REQUEST_TIMEOUT)
        .await
        .map_err(ClientError::into_cli_error)
}

pub async fn run(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    match matches.subcommand() {
        Some(("ls", _)) => {
            let mut client = connect(global).await?;
            let items = list(&mut client).await;
            client.close().await;
            let items = items.map_err(|e| {
                CliError::new(
                    "LIST_PERMISSIONS_FAILED",
                    format!("Failed to list permissions: {e}"),
                )
            })?;
            print_output(&json!(items), QuietId::Field("id"), || {
                let rows = items
                    .iter()
                    .map(|item| {
                        vec![
                            field(item, "agentShortId"),
                            short(&field(item, "id"), 8),
                            field(item, "name"),
                            field(item, "description"),
                        ]
                    })
                    .collect::<Vec<_>>();
                print_table(
                    &[
                        ("AGENT", 12),
                        ("REQ_ID", 12),
                        ("TOOL", 20),
                        ("DESCRIPTION", 50),
                    ],
                    &rows,
                );
            })
        }
        Some((verb @ ("allow" | "deny"), args)) => {
            let req = args
                .get_one::<String>("req_id")
                .filter(|s| !s.is_empty() && !args.get_flag("all"));
            let mut response = json!({"behavior": verb});
            if verb == "allow" {
                let updated_input = args
                    .get_one::<String>("input")
                    .filter(|s| !s.is_empty())
                    .map(|s| serde_json::from_str::<Value>(s))
                    .transpose()
                    .map_err(|e| {
                        CliError::new("INVALID_JSON", format!("Invalid JSON for --input: {e}"))
                            .with_details(r#"Provide valid JSON, e.g., --input '{"key": "value"}'"#)
                    })?;
                if let Some(input) = updated_input {
                    // Like the CLI's JSON.parse followed by a truthiness check.
                    let omit = match &input {
                        Value::Null | Value::Bool(false) => true,
                        Value::String(s) => s.is_empty(),
                        Value::Number(n) => n.as_f64() == Some(0.0),
                        _ => false,
                    };
                    if !omit {
                        response["updatedInput"] = input;
                    }
                }
            } else {
                if req.is_none() && !args.get_flag("all") {
                    return Err(CliError::new(
                        "MISSING_ARGUMENT",
                        "Request ID is required unless --all is specified",
                    ).with_details("Usage: paseo permit deny <agent> <req_id> or paseo permit deny <agent> --all"));
                }
                if let Some(message) = args.get_one::<String>("message").filter(|s| !s.is_empty()) {
                    response["message"] = json!(message);
                }
                if args.get_flag("interrupt") {
                    response["interrupt"] = json!(true);
                }
            }
            let mut client = connect(global).await?;
            let identifier = args.get_one::<String>("agent").expect("required agent");
            let result = respond(
                &mut client,
                identifier,
                req.map(String::as_str),
                verb,
                response,
            )
            .await;
            client.close().await;
            result
        }
        _ => Err(CliError::unknown("unknown permit subcommand")),
    }
}

fn short(id: &str, len: usize) -> String {
    id.chars().take(len).collect()
}

fn field(item: &Value, key: &str) -> String {
    item[key].as_str().unwrap_or_default().to_owned()
}

async fn list(client: &mut DaemonClient) -> Result<Vec<Value>, String> {
    let background = client
        .server_info()
        .features
        .as_ref()
        .and_then(|f| f.get("backgroundWorkspaces"))
        .and_then(Value::as_bool)
        .filter(|b| *b);
    let filter = AgentDirectoryFilter {
        query: None,
        workspace_id: None,
        cwd: None,
        labels: None,
        project_keys: None,
        statuses: None,
        include_archived: Some(true),
        archived_only: None,
        exclude_subagents: None,
        requires_attention: None,
        thinking_option_id: OptionalNullable::Missing,
        include_internal: None,
        include_background: background,
    };
    let mut items = Vec::new();
    let mut cursor = None;
    loop {
        let request_id = new_request_id();
        let message = SessionInboundMessage::FetchAgents(Box::new(FetchAgentsRequestPayload {
            request_id: request_id.clone(),
            scope: None,
            include_background: None,
            filter: Some(filter.clone()),
            order: None,
            sort: Some(vec![AgentSort {
                key: AgentSortKey::CreatedAt,
                direction: SortDirection::Desc,
            }]),
            page: Some(PageRequest {
                limit: PageLimit::new(200).expect("valid page limit"),
                cursor,
            }),
            subscribe: None,
            sync: None,
        }));
        let SessionOutboundMessage::FetchAgentsResponse { payload } = client
            .request(message, &request_id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Err("expected fetch_agents_response from daemon".into());
        };
        for entry in payload.entries {
            let agent = entry.agent;
            for p in agent.pending_permissions {
                items.push(json!({"id":p.id, "agentId":agent.id, "agentShortId":short(&agent.id,7),
                    "name":p.name, "description":p.description.or(p.title).as_deref().unwrap_or("-")}));
            }
        }
        cursor = payload
            .page_info
            .next_cursor
            .as_option()
            .and_then(|s| NonEmptyString::new(s.clone()).ok());
        if cursor.is_none() {
            return Ok(items);
        }
    }
}

async fn respond(
    client: &mut DaemonClient,
    identifier: &str,
    req: Option<&str>,
    verb: &str,
    response: Value,
) -> Result<(), CliError> {
    let failed = |message: &str| {
        CliError::new(
            format!("{}_PERMISSION_FAILED", verb.to_uppercase()),
            format!("Failed to {verb} permission: {message}"),
        )
    };
    let request_id = new_request_id();
    let fetch = SessionInboundMessage::FetchAgent {
        request_id: request_id.clone(),
        agent_id: identifier.into(),
    };
    let SessionOutboundMessage::FetchAgentResponse { payload } = client
        .request(fetch, &request_id)
        .await
        .map_err(|e| failed(&e.to_string()))?
    else {
        return Err(failed("expected fetch_agent_response from daemon"));
    };
    if let Some(error) = payload.error.as_option() {
        return Err(failed(error));
    }
    let agent = payload.agent.as_option().ok_or_else(|| {
        CliError::new("AGENT_NOT_FOUND", format!("Agent not found: {identifier}"))
            .with_details(r#"Use "paseo ls" to list available agents"#)
    })?;
    let agent_short = short(&agent.id, 7);
    let pending = agent.pending_permissions.as_slice();
    if pending.is_empty() {
        return Err(CliError::new(
            "NO_PENDING_PERMISSIONS",
            format!("No pending permissions for agent {agent_short}"),
        ));
    }
    let selected = if let Some(prefix) = req {
        let permission = pending
            .iter()
            .find(|p| p.id.starts_with(prefix))
            .ok_or_else(|| {
                let ids = pending
                    .iter()
                    .map(|p| short(&p.id, 8))
                    .collect::<Vec<_>>()
                    .join(", ");
                CliError::new(
                    "PERMISSION_NOT_FOUND",
                    format!("Permission request not found: {prefix}"),
                )
                .with_details(format!("Available requests: {ids}"))
            })?;
        std::slice::from_ref(permission)
    } else {
        pending
    };
    let response = serde_json::from_value(response).map_err(|e| unconfirmed(&selected[0].id, e))?;
    confirm(client, &agent.id, selected, response).await?;
    let result = if verb == "allow" { "allowed" } else { "denied" };
    let items = Value::Array(
        selected
            .iter()
            .map(|p| {
                json!({
                    "requestId": p.id, "agentId": agent.id, "agentShortId": agent_short,
                    "name": p.name, "result": result
                })
            })
            .collect(),
    );
    print_output(&items, QuietId::Field("requestId"), || {
        let rows = selected
            .iter()
            .map(|p| {
                vec![
                    short(&p.id, 8),
                    agent_short.clone(),
                    p.name.clone(),
                    result.to_owned(),
                ]
            })
            .collect::<Vec<_>>();
        print_styled_table(
            &[
                ("REQUEST ID", 12),
                ("AGENT", 10),
                ("TOOL", 20),
                ("RESULT", 10),
            ],
            &rows,
            TableStyle::Permission,
        );
    })
}

fn unconfirmed(id: &str, message: impl std::fmt::Display) -> CliError {
    CliError::new(
        "PERMISSION_RESPONSE_UNCONFIRMED",
        format!("Permission response unconfirmed for request {id}: {message}"),
    )
    .with_details(r#"Use "paseo permit ls" to check whether the request is still pending"#)
}

async fn confirm(
    client: &mut DaemonClient,
    agent: &str,
    selected: &[AgentPermissionRequest],
    response: AgentPermissionResponse,
) -> Result<(), CliError> {
    // Dispatch the entire batch before reading either direct replies or legacy events.
    const TIMEOUT: &str = "No response to agent_permission_response after 15000ms";
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut pending = Vec::new();
    for p in selected {
        let message = SessionInboundMessage::AgentPermissionResponse {
            agent_id: agent.into(),
            request_id: p.id.clone(),
            response: response.clone(),
        };
        timeout_at(deadline, client.send(message))
            .await
            .map_err(|_| unconfirmed(&p.id, TIMEOUT))?
            .map_err(|e| unconfirmed(&p.id, e))?;
        pending.push(p.id.as_str());
    }
    while let Some(&id) = pending.first() {
        match timeout_at(deadline, client.next_session_message_answering(Some(id))).await {
            Ok(Ok(SessionOutboundMessage::AgentPermissionResolved { payload }))
                if payload.agent_id == agent =>
            {
                pending.retain(|&other| other != payload.request_id);
            }
            Ok(Ok(_)) => {}
            Ok(Err(ClientError::Shared(paseo_client::ClientError::Rpc {
                request_id,
                message,
                ..
            }))) => {
                if pending.contains(&request_id.as_str()) {
                    return Err(unconfirmed(&request_id, message));
                }
            }
            Ok(Err(e)) => return Err(unconfirmed(id, e)),
            Err(_) => return Err(unconfirmed(id, TIMEOUT)),
        }
    }
    Ok(())
}
