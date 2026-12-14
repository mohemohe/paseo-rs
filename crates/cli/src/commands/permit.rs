pub fn command() -> clap::Command {
    clap::Command::new("permit")
        .about("Manage pending permission requests")
        .hide(true)
}

pub async fn run(
    matches: &clap::ArgMatches,
    global: &crate::home::GlobalOptions,
) -> Result<(), crate::output::CliError> {
    let _ = (matches, global);
    Err(crate::output::CliError::unknown("not implemented"))
}
