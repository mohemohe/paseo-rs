//! Native `paseo-rs` command-line entry point.
#![cfg_attr(not(unix), forbid(unsafe_code))]
#![cfg_attr(unix, deny(unsafe_code))]

mod client;
mod commands;
mod hidden_input;
mod home;
mod output;

use std::ffi::OsString;
use std::process::ExitCode;
use std::time::Duration;

use clap::ArgMatches;

use crate::home::GlobalOptions;
use crate::output::{
    CliError, OutputFormat, OutputOptions, parse_output_format, print_error, set_output_options,
};

const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Run the CLI with the process arguments.
pub fn run() -> ExitCode {
    let arguments = or_onboard(std::env::args_os().collect());
    let matches = match commands::root_command().try_get_matches_from(arguments) {
        Ok(matches) => matches,
        Err(error) => {
            let _ = error.print();
            return ExitCode::from(u8::from(error.exit_code() != 0));
        }
    };
    if let Some(("hooks", arguments)) = matches.subcommand() {
        commands::hooks::run(arguments);
        return ExitCode::SUCCESS;
    }
    #[cfg(unix)]
    if let Some(("terminal-host", arguments)) = matches.subcommand() {
        return commands::terminal_host::run(arguments);
    }
    let output = match resolve_output(&matches) {
        Ok(output) => output,
        Err(error) => {
            set_output_options(output_flags(&matches));
            print_error(&error, OutputFormat::Table);
            return ExitCode::FAILURE;
        }
    };
    set_output_options(output);
    let global = match global_options(&matches, output) {
        Ok(global) => global,
        Err(error) => {
            print_error(&error, output.format);
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            let error = CliError::unknown(format!("failed to start async runtime: {error}"));
            print_error(&error, global.output.format);
            return ExitCode::FAILURE;
        }
    };
    let exit_code = match runtime.block_on(dispatch(&matches, &global)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            print_error(&error, global.output.format);
            ExitCode::FAILURE
        }
    };
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
    exit_code
}

/// Without a command, the first thing to do is to set up.
fn or_onboard(mut arguments: Vec<OsString>) -> Vec<OsString> {
    let first = arguments.get(1).map(|first| first.to_string_lossy());
    if first.is_none_or(|first| matches!(&*first, "--relay" | "--no-relay")) {
        let at = arguments.len().min(1);
        arguments.insert(at, "onboard".into());
    }
    arguments
}

async fn dispatch(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    match matches.subcommand() {
        Some(("agent", submatches)) => commands::agent::run(submatches, global).await,
        Some((
            name @ ("ls" | "import" | "run" | "send" | "wait" | "stop" | "inspect" | "logs"
            | "attach" | "archive" | "delete"),
            args,
        )) => commands::agent::run_shortcut(name, args, global).await,
        Some(("access", m)) => commands::access::run(m, global).await,
        Some(("auth", m)) => commands::auth::run(m, global).await,
        Some(("daemon", submatches)) => commands::daemon::run(submatches, global).await,
        Some((name @ ("start" | "status" | "restart" | "reload" | "pair"), args)) => {
            commands::daemon::run_command(name, args, global).await
        }
        Some(("onboard", m)) => commands::onboard::run(m, global).await,
        Some(("hub", m)) => commands::hub::run(m, global).await,
        Some(("permit", m)) => commands::permit::run(m, global).await,
        Some(("provider", m)) => commands::provider::run(m, global).await,
        Some(("schedule", m)) => commands::schedule::run(m, global).await,
        Some(("heartbeat", m)) => commands::schedule::heartbeat::run(m, global).await,
        Some(("host", m)) => commands::host::run(m, global).await,
        Some(("script", m)) => commands::script::run(m, global).await,
        Some(("terminal", m)) => commands::terminal::run(m, global).await,
        Some(("worktree", m)) => commands::worktree::run(m, global).await,
        Some(("usage", m)) => commands::usage::run(m, global).await,
        Some(("plugin", submatches)) => commands::plugin::run(submatches, global).await,
        Some(("project", submatches)) => commands::project::run(submatches, global).await,
        Some(("clone", m)) => commands::project::clone(m, global).await,
        Some(("workspace", submatches)) => commands::workspace::run(submatches, global).await,
        Some((name, _)) => Err(CliError::unknown(format!("unknown command: {name}"))),
        None => Err(CliError::unknown("missing command")),
    }
}

fn resolve_output(matches: &ArgMatches) -> Result<OutputOptions, CliError> {
    let format = if flag_at_any_level(matches, "json") {
        OutputFormat::Json
    } else {
        parse_output_format(
            unique_global_value(matches, "format")?
                .as_deref()
                .unwrap_or("table"),
        )?
    };
    Ok(OutputOptions {
        format,
        ..output_flags(matches)
    })
}

fn output_flags(matches: &ArgMatches) -> OutputOptions {
    OutputOptions {
        format: OutputFormat::Table,
        no_color: flag_at_any_level(matches, "no-color"),
        quiet: flag_at_any_level(matches, "quiet"),
        no_headers: flag_at_any_level(matches, "no-headers"),
    }
}

fn global_options(matches: &ArgMatches, output: OutputOptions) -> Result<GlobalOptions, CliError> {
    let home = unique_global_value(matches, "home")?;
    let host = unique_global_value(matches, "host")?;
    Ok(GlobalOptions {
        home,
        host,
        json: output.structured(),
        output,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_command_means_onboard() {
        let given = |arguments: &[&str]| {
            let arguments = arguments.iter().map(OsString::from).collect();
            or_onboard(arguments)
                .into_iter()
                .map(|argument| argument.into_string().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(given(&["paseo-rs"]), ["paseo-rs", "onboard"]);
        assert_eq!(
            given(&["paseo-rs", "--no-relay"]),
            ["paseo-rs", "onboard", "--no-relay"]
        );
        assert_eq!(given(&["paseo-rs", "--help"]), ["paseo-rs", "--help"]);
        assert_eq!(given(&["paseo-rs", "ls"]), ["paseo-rs", "ls"]);
    }

    #[test]
    fn default_output_is_table() -> Result<(), Box<dyn std::error::Error>> {
        let matches = commands::root_command().try_get_matches_from(["paseo-rs", "agent", "ls"])?;
        assert_eq!(resolve_output(&matches)?.format, OutputFormat::Table);
        Ok(())
    }

    #[test]
    fn global_output_flags() -> Result<(), Box<dyn std::error::Error>> {
        let matches = commands::root_command().try_get_matches_from([
            "paseo-rs",
            "-q",
            "workspace",
            "-o",
            " YAML ",
            "ls",
            "--no-headers",
        ])?;
        let output = resolve_output(&matches)?;
        assert_eq!(
            output,
            OutputOptions {
                format: OutputFormat::Yaml,
                quiet: true,
                no_color: false,
                no_headers: true
            }
        );
        assert!(global_options(&matches, output)?.json);
        for args in [
            ["--json", "agent", "ls", "--format", "bogus"],
            ["--format", "bogus", "plugin", "ls", "--json"],
        ] {
            let matches = commands::root_command()
                .try_get_matches_from(std::iter::once("paseo-rs").chain(args))?;
            assert_eq!(resolve_output(&matches)?.format, OutputFormat::Json);
        }
        Ok(())
    }
}
