//! `agent archive`, `agent delete` and `agent detach`, and how they find the agent.

use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_protocol::{
    AgentSnapshot, AgentStatus, FetchAgentHistoryRequestPayload, NonEmptyString, PageLimit,
    PageRequest, SessionInboundMessage, SessionOutboundMessage,
};
use serde_json::json;

use super::{
    cancel_agent, connect, directory_filter, fetch_all_agents, is_same_or_descendant_path_lexical,
    supports_background, unexpected_response,
};
use crate::client::{ClientError, DaemonClient, new_request_id};
use crate::home::GlobalOptions;
use crate::output::{CliError, QuietId, print_output, print_table};

pub(super) fn archive_command() -> Command {
    Command::new("archive")
        .about("Archive an agent (soft-delete)")
        .arg(
            Arg::new("id")
                .required(true)
                .help("Agent ID, prefix, or name"),
        )
        .arg(
            Arg::new("force")
                .long("force")
                .action(ArgAction::SetTrue)
                .help("Force archive running agent (interrupts active run first)"),
        )
}

pub(super) fn delete_command() -> Command {
    Command::new("delete")
        .about("Delete an agent (interrupt if running, then hard-delete)")
        .arg(Arg::new("id").help("Agent ID (or prefix) - optional if --all or --cwd specified"))
        .arg(
            Arg::new("all")
                .long("all")
                .action(ArgAction::SetTrue)
                .help("Delete all agents"),
        )
        .arg(
            Arg::new("cwd")
                .long("cwd")
                .value_name("path")
                .help("Delete all agents in directory"),
        )
}

pub(super) fn detach_command() -> Command {
    Command::new("detach")
        .about("Make a subagent independent without stopping or moving it")
        .arg(
            Arg::new("id")
                .required(true)
                .help("Agent ID, prefix, or name"),
        )
}

/// The agents that `stop` and `delete` act on.
#[derive(Debug, PartialEq)]
pub(super) enum Selection<'a> {
    Id(&'a str),
    Cwd(&'a str),
    All,
}

impl Selection<'_> {
    pub(super) fn covers(&self, agent: &AgentSnapshot) -> bool {
        match self {
            Self::Id(_) => false,
            Self::Cwd(path) => is_same_or_descendant_path_lexical(path, &agent.cwd),
            Self::All => true,
        }
    }
}

/// Upstream `parseAgentSelection` (packages/cli/src/utils/agent-directory.ts).
pub(super) fn selection<'a>(
    command: &str,
    matches: &'a ArgMatches,
) -> Result<Selection<'a>, CliError> {
    let value = |name: &str| matches.get_one::<String>(name).map(String::as_str);
    let (id, all, cwd) = (value("id"), matches.get_flag("all"), value("cwd"));
    let details = format!("Usage: paseo agent {command} <id> | --all | --cwd <path>");
    let set = |value: Option<&str>| value.is_some_and(|text| !text.is_empty());
    if !set(id) && !all && !set(cwd) {
        return Err(CliError::new(
            "MISSING_ARGUMENT",
            "Agent ID required unless --all or --cwd is specified",
        )
        .with_details(details));
    }
    if [id.is_some(), all, cwd.is_some()]
        .into_iter()
        .filter(|given| *given)
        .count()
        > 1
    {
        return Err(CliError::new(
            "INVALID_OPTIONS",
            "Choose only one of an agent ID, --all or --cwd.",
        )
        .with_details(details));
    }
    Ok(match (id, cwd) {
        (Some(id), _) => Selection::Id(id),
        (_, Some(cwd)) => Selection::Cwd(cwd),
        _ => Selection::All,
    })
}

async fn fetch_agent(
    client: &mut DaemonClient,
    identifier: &str,
) -> Result<Option<AgentSnapshot>, CliError> {
    match super::resolve_agent(client, identifier).await {
        Ok(agent) => Ok(Some(agent)),
        Err(error) if error.code == "AGENT_NOT_FOUND" => Ok(None),
        Err(error) => Err(error),
    }
}

/// Finds the agent that `identifier` names: its ID, an ID prefix, or (part of) its title.
///
/// The daemon checks the identifier first, because it knows every stored agent. Letter case and
/// partial titles, which it does not match, are looked up in the directory.
/// Upstream `resolveAgentEntry` (packages/cli/src/utils/agent-directory.ts).
pub(super) async fn resolve_entry(
    client: &mut DaemonClient,
    identifier: &str,
) -> Result<Option<AgentSnapshot>, CliError> {
    let trimmed = identifier.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let lower = trimmed.to_lowercase();
    if is_full_id(trimmed) {
        // A daemon before 0.16 can answer with an agent titled like the ID.
        let found = fetch_agent(client, &lower).await?;
        return Ok(found.filter(|agent| agent.id.to_lowercase() == lower));
    }
    if lower != trimmed
        && lower
            .chars()
            .all(|c| matches!(c, 'a'..='f' | '0'..='9' | '-'))
        && let Some(agent) = fetch_agent(client, &lower).await?
        && agent.id.to_lowercase().starts_with(&lower)
    {
        return Ok(Some(agent));
    }
    if let Some(agent) = fetch_agent(client, trimmed).await? {
        return Ok(Some(agent));
    }
    let filter = paseo_protocol::AgentDirectoryFilter {
        include_background: supports_background(client).then_some(true),
        ..directory_filter(true)
    };
    let agents = fetch_all_agents(client, None, Some(filter)).await?;
    let mut found = matching(&lower, agents, |agent| {
        (&agent.id, agent.title.as_option().map(String::as_str))
    });
    if found.len() > 1 {
        let mut ids = found
            .iter()
            .take(5)
            .map(|agent| agent.id.chars().take(8).collect::<String>())
            .collect::<Vec<_>>()
            .join(", ");
        if found.len() > 5 {
            ids.push_str(", …");
        }
        return Err(CliError::unknown(format!(
            "Agent identifier \"{trimmed}\" is ambiguous ({ids})"
        )));
    }
    Ok(found.pop())
}

fn is_full_id(value: &str) -> bool {
    let parts = value.split('-').collect::<Vec<_>>();
    parts.len() == 5
        && parts.iter().zip([8, 4, 4, 4, 12]).all(|(part, length)| {
            part.len() == length && part.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

/// The agents that a lower-case `query` names, by the best kind of match there is.
/// Upstream `matchAgents` (packages/cli/src/utils/client.ts).
fn matching<T>(query: &str, agents: Vec<T>, names: impl Fn(&T) -> (&str, Option<&str>)) -> Vec<T> {
    let rank = |agent: &T| {
        let (id, title) = names(agent);
        let (id, title) = (id.to_lowercase(), title.map(str::to_lowercase));
        if id == query {
            Some(0)
        } else if id.starts_with(query) {
            Some(1)
        } else if title.as_deref() == Some(query) {
            Some(2)
        } else if title.is_some_and(|title| title.contains(query)) {
            Some(3)
        } else {
            None
        }
    };
    let ranks = agents.iter().map(&rank).collect::<Vec<_>>();
    let best = ranks.iter().flatten().min().copied();
    agents
        .into_iter()
        .zip(ranks)
        .filter(|(_, rank)| rank.is_some() && *rank == best)
        .map(|(agent, _)| agent)
        .collect()
}

pub(super) async fn run(
    name: &str,
    matches: &ArgMatches,
    global: &GlobalOptions,
) -> Result<(), CliError> {
    match name {
        "archive" => archive(matches, global).await,
        "delete" => delete(matches, global).await,
        _ => detach(matches, global).await,
    }
}

fn identifier(matches: &ArgMatches) -> &str {
    matches
        .get_one::<String>("id")
        .map(String::as_str)
        .unwrap_or_default()
}

fn short(id: &str) -> String {
    id.chars().take(7).collect()
}

async fn archive(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let name = identifier(matches);
    if name.trim().is_empty() {
        return Err(CliError::new("MISSING_AGENT_ID", "Agent ID is required")
            .with_details("Usage: paseo agent archive <id-or-name>"));
    }
    let mut client = connect(global).await?;
    let result = archive_agent(&mut client, name, matches.get_flag("force")).await;
    client.close().await;
    let (id, at) = result?;
    print_output(
        &json!({"agentId": id, "status": "archived", "archivedAt": at}),
        QuietId::Field("agentId"),
        || {
            print_table(
                &[("AGENT ID", 0), ("STATUS", 0), ("ARCHIVED AT", 0)],
                &[vec![id.clone(), "archived".to_owned(), at.clone()]],
            );
        },
    )
}

async fn archive_agent(
    client: &mut DaemonClient,
    name: &str,
    force: bool,
) -> Result<(String, String), CliError> {
    let failed = |error: CliError| {
        CliError::new(
            "ARCHIVE_FAILED",
            format!("Failed to archive agent: {error}"),
        )
    };
    let Some(agent) = resolve_entry(client, name).await.map_err(failed)? else {
        return Err(
            CliError::new("AGENT_NOT_FOUND", format!("Agent not found: {name}"))
                .with_details("Use \"paseo ls\" to list available agents"),
        );
    };
    if let Some(at) = agent.archived_at.as_value() {
        return Err(CliError::new(
            "AGENT_ALREADY_ARCHIVED",
            format!("Agent {} is already archived", short(&agent.id)),
        )
        .with_details(format!("Archived at: {at}")));
    }
    if agent.status == AgentStatus::Running && !force {
        return Err(CliError::new(
            "AGENT_RUNNING",
            format!("Agent {} is currently running", short(&agent.id)),
        )
        .with_details("Use --force to archive a running agent (it will interrupt the active run), or stop it first with: paseo agent stop. Use paseo agent delete to hard-delete it."));
    }
    let request_id = new_request_id();
    let message = SessionInboundMessage::ArchiveAgent {
        request_id: request_id.clone(),
        agent_id: agent.id.clone(),
    };
    let response = client
        .request(message, &request_id)
        .await
        .map_err(|error| failed(error.into_cli_error()))?;
    let SessionOutboundMessage::AgentArchived { payload } = response else {
        return Err(failed(unexpected_response("agent_archived")));
    };
    Ok((agent.id, payload.archived_at))
}

/// Every stored agent, including archived ones and those whose provider is unavailable.
async fn fetch_history(client: &mut DaemonClient) -> Result<Vec<AgentSnapshot>, CliError> {
    let mut agents = Vec::new();
    let mut cursor = None;
    loop {
        let request_id = new_request_id();
        let message =
            SessionInboundMessage::FetchAgentHistory(Box::new(FetchAgentHistoryRequestPayload {
                request_id: request_id.clone(),
                filter: None,
                search: None,
                sort: None,
                page: Some(PageRequest {
                    limit: PageLimit::new(200).expect("valid page limit"),
                    cursor,
                }),
            }));
        let response = client
            .request(message, &request_id)
            .await
            .map_err(ClientError::into_cli_error)?;
        let SessionOutboundMessage::FetchAgentHistoryResponse { payload } = response else {
            return Err(unexpected_response("fetch_agent_history_response"));
        };
        agents.extend(payload.entries.into_iter().map(|entry| entry.agent));
        cursor = payload
            .page_info
            .next_cursor
            .as_option()
            .and_then(|next| NonEmptyString::new(next.clone()).ok());
        if cursor.is_none() {
            return Ok(agents);
        }
    }
}

async fn delete_agent(client: &mut DaemonClient, agent: &AgentSnapshot) -> Result<(), CliError> {
    if agent.status == AgentStatus::Running {
        // The delete interrupts the run as well.
        let _ = cancel_agent(client, &agent.id).await;
    }
    let request_id = new_request_id();
    let message = SessionInboundMessage::DeleteAgent {
        request_id: request_id.clone(),
        agent_id: agent.id.clone(),
    };
    match client
        .request(message, &request_id)
        .await
        .map_err(ClientError::into_cli_error)?
    {
        SessionOutboundMessage::AgentDeleted { .. } => Ok(()),
        _ => Err(unexpected_response("agent_deleted")),
    }
}

async fn delete(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let selection = selection("delete", matches)?;
    let mut client = connect(global).await?;
    let targets = match selection {
        Selection::Id(id) => super::resolve_agent(&mut client, id)
            .await
            .map(|agent| vec![agent]),
        _ => fetch_history(&mut client).await.map(|mut agents| {
            agents.retain(|agent| selection.covers(agent));
            agents
        }),
    };
    let agents = match targets {
        Ok(agents) => agents,
        Err(error) => {
            client.close().await;
            return Err(match (error.code.as_str(), selection) {
                ("AGENT_NOT_FOUND", Selection::Id(id)) => {
                    CliError::new("AGENT_NOT_FOUND", format!("No agent found matching: {id}"))
                        .with_details("Use `paseo ls` to list available agents")
                }
                _ => CliError::new(
                    "DELETE_AGENT_FAILED",
                    format!("Failed to delete agent(s): {error}"),
                ),
            });
        }
    };
    let mut deleted = Vec::new();
    for agent in agents {
        match delete_agent(&mut client, &agent).await {
            Ok(()) => deleted.push(agent.id),
            Err(error) => eprintln!(
                "Warning: Failed to delete agent {}: {error}",
                short(&agent.id)
            ),
        }
    }
    client.close().await;
    print_output(
        &json!({"deletedCount": deleted.len(), "agentIds": deleted}),
        QuietId::Fields("agentIds"),
        || print_table(&[("DELETED", 0)], &[vec![deleted.len().to_string()]]),
    )
}

async fn detach(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let name = identifier(matches);
    let failed = |error: CliError| {
        CliError::new("DETACH_FAILED", format!("Failed to detach agent: {error}"))
    };
    let mut client = connect(global).await?;
    let result = async {
        let Some(agent) = resolve_entry(&mut client, name).await.map_err(failed)? else {
            return Err(CliError::new(
                "AGENT_NOT_FOUND",
                format!("Agent not found: {name}"),
            ));
        };
        let request_id = new_request_id();
        let response = client
            .request(
                paseo_client::detach_agent_request(&request_id, &agent.id),
                &request_id,
            )
            .await
            .map_err(|error| failed(error.into_cli_error()))?;
        let SessionOutboundMessage::AgentDetachResponse { payload } = response else {
            return Err(failed(unexpected_response("agent.detach.response")));
        };
        if !payload.accepted {
            return Err(failed(CliError::unknown(
                payload
                    .error
                    .as_option()
                    .map_or("detachAgent rejected", String::as_str),
            )));
        }
        Ok(agent.id)
    }
    .await;
    client.close().await;
    let id = result?;
    print_output(
        &json!({"agentId": id, "status": "detached"}),
        QuietId::Field("agentId"),
        || {
            print_table(
                &[("AGENT ID", 0), ("STATUS", 0)],
                &[vec![id.clone(), "detached".to_owned()]],
            );
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_best_kind_of_match_wins() {
        let agents = [
            ("abc1", Some("Fix login")),
            ("abd2", Some("Login")),
            ("fff3", Some("ABC1 notes")),
            ("fff4", None),
        ];
        let find = |query: &str| {
            matching(query, agents.to_vec(), |agent| *agent)
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
        };
        assert_eq!(find("abc1"), ["abc1"]);
        assert_eq!(find("ab"), ["abc1", "abd2"]);
        assert_eq!(find("login"), ["abd2"]);
        assert_eq!(find("notes"), ["fff3"]);
        assert_eq!(find("logi"), ["abc1", "abd2"]);
        assert!(find("none").is_empty());
    }

    #[test]
    fn one_selector_is_required() {
        let parse = |args: &[&str]| {
            let args = [&["delete"], args].concat();
            delete_command().try_get_matches_from(args).unwrap()
        };
        let select = |args: &[&str]| {
            selection("delete", &parse(args))
                .map(|selection| format!("{selection:?}"))
                .map_err(|error| error.code)
        };
        assert_eq!(select(&["a"]).unwrap(), "Id(\"a\")");
        assert_eq!(select(&["--cwd", "/x"]).unwrap(), "Cwd(\"/x\")");
        assert_eq!(select(&["--all"]).unwrap(), "All");
        assert_eq!(select(&[]).unwrap_err(), "MISSING_ARGUMENT");
        assert_eq!(select(&["a", "--all"]).unwrap_err(), "INVALID_OPTIONS");
        assert_eq!(
            select(&["--all", "--cwd", "/x"]).unwrap_err(),
            "INVALID_OPTIONS"
        );
    }

    #[test]
    fn full_ids_are_recognized() {
        assert!(is_full_id("0F8FAD5B-d9cb-469f-a165-70867728950e"));
        assert!(!is_full_id("0f8fad5b-d9cb-469f-a165"));
        assert!(!is_full_id("0f8fad5b-d9cb-469f-a165-70867728950g"));
    }
}
