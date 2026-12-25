//! `heartbeat`: recurring prompts for the agent that runs the command
//! (upstream packages/cli/src/commands/heartbeat).

use clap::{Arg, ArgMatches, Command};
use paseo_client::{DaemonClient, ScheduleCreateOptions, SchedulePatch};
use paseo_protocol::{ScheduleCadence, ScheduleCreateTarget, ScheduleTarget};

use super::{input, option, rows};
use crate::commands::connect;
use crate::home::GlobalOptions;
use crate::output::CliError;

pub fn command() -> Command {
    let cadence = |command: Command| {
        command
            .arg(option("cron", "expr", "Five-field cron cadence").required(true))
            .arg(option("timezone", "iana", "IANA time zone"))
    };
    let id = || Arg::new("id").required(true).help("Heartbeat ID");
    Command::new("heartbeat")
        .about("Manage this agent's heartbeats")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            cadence(
                Command::new("create")
                    .about("Create a recurring prompt for this agent")
                    .arg(Arg::new("prompt").required(true).help("Prompt to send")),
            )
            .arg(option("name", "name", "Heartbeat name"))
            .arg(option("max-runs", "n", "Maximum number of runs").allow_negative_numbers(true))
            .arg(option("expires-in", "duration", "Time to live")),
        )
        .subcommand(cadence(
            Command::new("update")
                .about("Change a heartbeat cron cadence")
                .arg(id()),
        ))
        .subcommand(Command::new("delete").about("Delete a heartbeat").arg(id()))
}

pub async fn run(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let (operation, args) = matches
        .subcommand()
        .ok_or_else(|| CliError::unknown("unknown heartbeat subcommand"))?;
    let agent = std::env::var("PASEO_AGENT_ID")
        .ok()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| CliError::unknown("Heartbeat commands must run inside a Paseo agent"))?;
    let mut client = connect(global).await?.into_inner();
    let result = execute(&mut client, operation, args, agent).await;
    client.close().await;
    let code = format!("HEARTBEAT_{}_FAILED", operation.to_uppercase());
    result.map_err(|error| error.in_action(&code, &format!("{operation} heartbeat")))
}

fn cadence(args: &ArgMatches) -> Result<ScheduleCadence, CliError> {
    let expression = input::trimmed(args, "cron").unwrap_or_default();
    if expression.is_empty() {
        return Err(CliError::unknown("--cron is required"));
    }
    Ok(ScheduleCadence::Cron {
        expression: expression.to_owned(),
        timezone: input::trimmed(args, "timezone")
            .filter(|zone| !zone.is_empty())
            .map(str::to_owned),
    })
}

fn max_runs(args: &ArgMatches) -> Result<Option<u64>, CliError> {
    input::value(args, "max-runs")
        .map(|text| {
            text.parse()
                .ok()
                .filter(|runs| *runs > 0 && !text.starts_with('+'))
                .ok_or_else(|| CliError::unknown("--max-runs must be a positive integer"))
        })
        .transpose()
}

async fn execute(
    client: &mut DaemonClient,
    operation: &str,
    args: &ArgMatches,
    agent: String,
) -> Result<(), CliError> {
    if operation == "create" {
        let options = ScheduleCreateOptions {
            name: input::trimmed(args, "name")
                .filter(|name| !name.is_empty())
                .map(str::to_owned),
            max_runs: max_runs(args)?,
            expires_at: input::value(args, "expires-in")
                .map(input::expiration)
                .transpose()?,
            run_on_create: None,
        };
        let prompt = input::trimmed(args, "prompt").unwrap_or_default();
        let target = ScheduleCreateTarget::Agent { agent_id: agent };
        let payload = client
            .schedule_create(prompt, cadence(args)?, target, options)
            .await?;
        return rows::single(
            payload
                .schedule
                .0
                .ok_or_else(|| CliError::unknown("Heartbeat creation failed"))?,
        );
    }
    let id = input::value(args, "id").unwrap_or_default();
    let cadence = (operation == "update").then(|| cadence(args)).transpose()?;
    let schedule = client
        .schedule_inspect(id)
        .await?
        .schedule
        .0
        .ok_or_else(|| CliError::unknown(format!("Heartbeat not found: {id}")))?;
    if !matches!(&schedule.target, ScheduleTarget::Agent { agent_id } if *agent_id == agent) {
        return Err(CliError::unknown(format!(
            "Heartbeat {id} does not belong to agent {agent}"
        )));
    }
    let Some(cadence) = cadence else {
        return rows::deleted(client.schedule_delete(id).await?.schedule_id);
    };
    let patch = SchedulePatch {
        cadence: Some(cadence),
        ..Default::default()
    };
    let payload = client.schedule_update(id, patch).await?;
    rows::single(
        payload
            .schedule
            .0
            .ok_or_else(|| CliError::unknown(format!("Heartbeat update failed: {id}")))?
            .into(),
    )
}
