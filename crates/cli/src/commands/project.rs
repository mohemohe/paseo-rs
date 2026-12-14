use clap::Command;
use paseo_protocol::{ProjectKind, SessionOutboundMessage};

use crate::client::new_request_id;
use crate::commands::daemon_request;
use crate::home::GlobalOptions;
use crate::output::{CliError, QuietId, print_output, print_table};

pub fn command() -> Command {
    Command::new("project")
        .about("Manage projects")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(Command::new("ls").about("List projects"))
}

pub async fn run(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    match matches.subcommand() {
        Some(("ls", _)) => list(global).await,
        _ => Err(CliError::unknown("unknown project subcommand")),
    }
}

async fn list(global: &GlobalOptions) -> Result<(), CliError> {
    let request_id = new_request_id();
    let message = paseo_client::project_list_request(&request_id, None);
    let response = daemon_request(global, message, &request_id).await?;
    let SessionOutboundMessage::ProjectListResponse { payload } = response else {
        return Err(CliError::new(
            "DAEMON_PROTOCOL_ERROR",
            "expected project.list.response from daemon",
        ));
    };

    let rows = payload
        .projects
        .iter()
        .map(|project| {
            serde_json::json!({
                "projectId": project.project_id,
                "name": project.project_display_name,
                "kind": project.project_kind,
                "path": project.project_root_path,
            })
        })
        .collect();
    print_output(
        &serde_json::Value::Array(rows),
        QuietId::Field("projectId"),
        || {
            let rows = payload
                .projects
                .into_iter()
                .map(|project| {
                    let kind = match project.project_kind {
                        ProjectKind::Git => "git",
                        ProjectKind::NonGit => "non_git",
                        ProjectKind::Directory => "directory",
                    };
                    vec![
                        project.project_id,
                        project.project_display_name,
                        kind.to_owned(),
                        project.project_root_path,
                    ]
                })
                .collect::<Vec<_>>();
            print_table(
                &[("PROJECT ID", 20), ("NAME", 24), ("KIND", 10), ("PATH", 42)],
                &rows,
            );
        },
    )
}
