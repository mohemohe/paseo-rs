//! Native `paseo-rs` command-line entry point.
#![forbid(unsafe_code)]

mod client;
mod commands;
mod home;
mod output;

use std::process::ExitCode;
use std::time::Duration;

use clap::ArgMatches;

use crate::home::GlobalOptions;
use crate::output::{CliError, print_error};

const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

fn main() -> ExitCode {
    let matches = match commands::root_command().try_get_matches() {
        Ok(matches) => matches,
        Err(error) => {
            let _ = error.print();
            return ExitCode::from(error.exit_code() as u8);
        }
    };
    let global = match global_options(&matches) {
        Ok(global) => global,
        Err(error) => {
            print_error(&error, flag_at_any_level(&matches, "json"));
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            let error = CliError::unknown(format!("failed to start async runtime: {error}"));
            print_error(&error, global.json);
            return ExitCode::FAILURE;
        }
    };
    let exit_code = match runtime.block_on(dispatch(&matches, &global)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            print_error(&error, global.json);
            ExitCode::FAILURE
        }
    };
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
    exit_code
}

async fn dispatch(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    match matches.subcommand() {
        Some(("agent", submatches)) => commands::agent::run(submatches, global).await,
        Some(("daemon", submatches)) => commands::daemon::run(submatches, global).await,
        Some(("plugin", submatches)) => commands::plugin::run(submatches, global).await,
        Some(("project", submatches)) => commands::project::run(submatches, global).await,
        Some(("workspace", submatches)) => commands::workspace::run(submatches, global).await,
        Some((name, _)) => Err(CliError::unknown(format!("unknown command: {name}"))),
        None => Err(CliError::unknown("missing command")),
    }
}

fn global_options(matches: &ArgMatches) -> Result<GlobalOptions, CliError> {
    let home = unique_global_value(matches, "home")?;
    let host = unique_global_value(matches, "host")?;
    Ok(GlobalOptions {
        home,
        host,
        json: flag_at_any_level(matches, "json"),
    })
}

fn unique_global_value(matches: &ArgMatches, name: &str) -> Result<Option<String>, CliError> {
    let mut values = Vec::new();
    collect_string_values(matches, name, &mut values);
    values.sort();
    values.dedup();
    if values.len() > 1 {
        return Err(CliError::new(
            "TARGET_AMBIGUOUS",
            format!("Conflicting duplicate --{name} selectors."),
        ));
    }
    Ok(values.into_iter().next().map(str::to_owned))
}

fn collect_string_values<'a>(matches: &'a ArgMatches, name: &str, values: &mut Vec<&'a str>) {
    if let Some(value) = matches.get_one::<String>(name) {
        values.push(value.as_str());
    }
    if let Some((_, submatches)) = matches.subcommand() {
        collect_string_values(submatches, name, values);
    }
}

fn flag_at_any_level(matches: &ArgMatches, name: &str) -> bool {
    matches.get_flag(name)
        || matches
            .subcommand()
            .is_some_and(|(_, submatches)| flag_at_any_level(submatches, name))
}
