//! `terminal-host <protocol> <directory>`: the process one terminal of a daemon lives in. The
//! daemon starts it; it is no command for people.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command, value_parser};

pub fn command() -> Command {
    Command::new("terminal-host")
        .hide(true)
        .arg(Arg::new("protocol").required(true))
        .arg(
            Arg::new("directory")
                .required(true)
                .value_parser(value_parser!(PathBuf)),
        )
}

pub fn run(matches: &ArgMatches) -> ExitCode {
    let protocol = matches
        .get_one::<String>("protocol")
        .expect("clap requires the protocol");
    let directory = matches
        .get_one::<PathBuf>("directory")
        .expect("clap requires the directory");
    paseo_daemon::run_terminal_host(protocol, directory)
}
