pub mod heartbeat;
mod input;
mod rows;

use crate::client::cli_identity;
use crate::home::{GlobalOptions, resolve_connection_target, select_daemon_target};
use crate::output::CliError;
use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_client::{DEFAULT_REQUEST_TIMEOUT, DaemonClient, DaemonTarget};
use paseo_protocol::{RequiredNullable, ScheduleTarget};

fn flag(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .action(ArgAction::SetTrue)
        .help(help)
}
fn option(name: &'static str, label: &'static str, help: &'static str) -> Arg {
    Arg::new(name).long(name).value_name(label).help(help)
}
fn fields(c: Command) -> Command {
    c.arg(option(
        "every",
        "duration",
        "Cron-compatible cadence preset (for example: 5m, 1h)",
    ))
    .arg(option("cron", "expr", "Cron cadence expression"))
    .arg(option(
        "timezone",
        "iana",
        "IANA time zone for cron cadence (default: UTC)",
    ))
    .arg(option(
        "name",
        "name",
        "Schedule name (empty string clears the name on update)",
    ))
    .arg(option(
        "provider",
        "provider",
        "Agent provider or provider/model",
    ))
    .arg(option("mode", "mode", "Provider-specific mode"))
    .arg(option(
        "cwd",
        "path",
        "Working directory (required on create with --host)",
    ))
    .arg(
        flag(
            "archive-on-finish",
            "Archive each run's workspace when the run ends (default)",
        )
        .overrides_with("no-archive-on-finish"),
    )
    .arg(flag(
        "no-archive-on-finish",
        "Keep each run's workspace and agent active",
    ))
    .arg(option("max-runs", "n", "Maximum number of runs").allow_negative_numbers(true))
    .arg(option(
        "expires-in",
        "duration",
        "Time to live for the schedule",
    ))
}
fn by_id(name: &'static str, help: &'static str) -> Command {
    Command::new(name)
        .about(help)
        .arg(Arg::new("id").required(true).help("Schedule ID"))
}
pub fn command() -> Command {
    Command::new("schedule")
        .about("Manage recurring schedules")
        .subcommand_required(true)
        .subcommand(
            fields(
                Command::new("create").about("Create a schedule").arg(
                    Arg::new("prompt")
                        .required(true)
                        .help("Prompt to run on the schedule"),
                ),
            )
            .arg(option("target", "target", "Legacy schedule target").hide(true))
            .arg(option(
                "thinking",
                "id",
                "Thinking option ID for new-agent runs",
            ))
            .arg(flag("run-now", "Fire one immediate run on creation")),
        )
        .subcommand(
            Command::new("ls")
                .about("List new-agent schedules")
                .arg(flag("all", "Include schedules targeting existing agents")),
        )
        .subcommand(by_id("inspect", "Inspect a schedule"))
        .subcommand(by_id("logs", "Show recent schedule run logs"))
        .subcommand(by_id("pause", "Pause a schedule"))
        .subcommand(by_id("resume", "Resume a paused schedule"))
        .subcommand(by_id("delete", "Delete a schedule"))
        .subcommand(by_id(
            "run-once",
            "Manually trigger a single run of a schedule without affecting cadence",
        ))
        .subcommand(
            fields(by_id("update", "Update an existing schedule in place"))
                .arg(option("prompt", "text", "Replace the schedule prompt"))
                .arg(option("model", "model", "New agent model"))
                .arg(flag("no-max-runs", "Clear the max-runs limit"))
                .arg(flag("no-expires-in", "Clear the expiration")),
        )
}

pub async fn run(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let (op, m) = matches
        .subcommand()
        .ok_or_else(|| CliError::unknown("missing schedule command"))?;
    let target = select_daemon_target(global, false)?;
    let id = m
        .try_get_one::<String>("id")
        .ok()
        .flatten()
        .map(String::as_str)
        .unwrap_or_default();
    let create = (op == "create")
        .then(|| input::create(m, matches!(target, DaemonTarget::Endpoint { .. })))
        .transpose()?;
    let patch = (op == "update").then(|| input::update(m, id)).transpose()?;
    let connection = resolve_connection_target(&target)?;
    let mut client = DaemonClient::connect(
        &connection.listen,
        &connection.client_home,
        DEFAULT_REQUEST_TIMEOUT,
        &cli_identity(),
    )
    .await?;
    let (code, action) = match op {
        "ls" => ("LIST", "list schedules"),
        "logs" => ("LOGS", "read schedule logs"),
        "run-once" => ("RUN_ONCE", "run schedule once"),
        "create" => ("CREATE", "create schedule"),
        "inspect" => ("INSPECT", "inspect schedule"),
        "pause" => ("PAUSE", "pause schedule"),
        "resume" => ("RESUME", "resume schedule"),
        "update" => ("UPDATE", "update schedule"),
        _ => ("DELETE", "delete schedule"),
    };
    let failed = |reason: String| {
        CliError::new(
            format!("SCHEDULE_{code}_FAILED"),
            format!("Failed to {action}: {reason}"),
        )
    };
    let check = |error: RequiredNullable<String>| match error.0 {
        Some(e) => Err(failed(e)),
        None => Ok(()),
    };
    let missing = || failed(format!("Failed to {action}: {id}"));
    let result = async {
        if let Some(c) = create {
            let p = client
                .schedule_create(&c.prompt, c.cadence, c.target, c.options)
                .await?;
            check(p.error)?;
            return rows::single(
                p.schedule
                    .0
                    .ok_or_else(|| failed("Schedule creation failed".into()))?,
            );
        }
        if op == "ls" {
            let p = client.schedule_list().await?;
            check(p.error)?;
            return rows::list(p.schedules, m.get_flag("all"));
        }
        if op == "delete" {
            let p = client.schedule_delete(id).await?;
            check(p.error)?;
            return rows::deleted(p.schedule_id);
        }
        let p = client.schedule_inspect(id).await?;
        check(p.error)?;
        let record = p
            .schedule
            .0
            .filter(|s| matches!(s.target, ScheduleTarget::NewAgent { .. }))
            .ok_or_else(|| failed(format!("Schedule not found: {id}")))?;
        if let Some(patch) = patch {
            let p = client.schedule_update(id.trim(), patch).await?;
            check(p.error)?;
            return rows::inspect(p.schedule.0.ok_or_else(missing)?);
        }
        match op {
            "inspect" => rows::inspect(record),
            "logs" => {
                let p = client.schedule_logs(id).await?;
                check(p.error)?;
                rows::logs(p.runs)
            }
            "pause" => {
                let p = client.schedule_pause(id).await?;
                check(p.error)?;
                rows::single(p.schedule.0.ok_or_else(missing)?)
            }
            "resume" => {
                let p = client.schedule_resume(id).await?;
                check(p.error)?;
                rows::single(p.schedule.0.ok_or_else(missing)?)
            }
            "run-once" => {
                let p = client
                    .schedule_run_once(id, std::time::Duration::from_secs(60))
                    .await?;
                check(p.error)?;
                rows::single(p.schedule.0.ok_or_else(missing)?.into())
            }
            _ => Err(CliError::unknown("unknown schedule command")),
        }
    }
    .await;
    client.close().await;
    result
}
