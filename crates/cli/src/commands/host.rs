//! `host`: the hosts that the daemon connects to (upstream packages/cli/src/commands/host).

use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_client::DaemonClient;
use paseo_protocol::{
    ConnectedHost, HostMetadata, HostsAddInput, HostsUpdatePatch, OptionalNullable,
};
use serde_json::json;

use crate::commands::{connect, supports};
use crate::home::GlobalOptions;
use crate::output::{CliError, QuietId, print_output, print_table};

pub fn command() -> Command {
    let id = || Arg::new("registration-id").required(true);
    let label = || Arg::new("label").long("label").value_name("name");
    let meta = |help: &'static str| {
        Arg::new("meta")
            .long("meta")
            .value_name("key=value")
            .action(ArgAction::Append)
            .help(help)
    };
    let by_id = |name: &'static str, about: &'static str| Command::new(name).about(about).arg(id());
    Command::new("host")
        .about("Manage hosts connected to the selected daemon")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("ls").about("List saved hosts, including disabled and failed entries"),
        )
        .subcommand(
            Command::new("add")
                .about("Save a host and connect to it")
                .arg(Arg::new("connection").required(true))
                .arg(label())
                .arg(meta("Set metadata")),
        )
        .subcommand(
            by_id("update", "Change a saved host")
                .arg(label())
                .arg(
                    Arg::new("connection")
                        .long("connection")
                        .value_name("connection"),
                )
                .arg(
                    Arg::new("replace-identity")
                        .long("replace-identity")
                        .action(ArgAction::SetTrue)
                        .help("Accept a new destination identity"),
                )
                .arg(meta("Replace supplied metadata keys"))
                .arg(
                    Arg::new("remove-meta")
                        .long("remove-meta")
                        .value_name("key")
                        .action(ArgAction::Append)
                        .help("Remove a metadata key"),
                ),
        )
        .subcommand(by_id("inspect", "Show a saved host"))
        .subcommand(by_id("enable", "Connect to a saved host"))
        .subcommand(by_id("disable", "Stop connecting to a saved host"))
        .subcommand(by_id("rm", "Remove a saved host"))
}

pub async fn run(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let (operation, args) = matches
        .subcommand()
        .ok_or_else(|| CliError::unknown("unknown host subcommand"))?;
    let client = connect(global).await?;
    if !supports(&client, "connectedHosts") {
        client.close().await;
        return Err(CliError::new(
            "unsupported_capability",
            "Update the managing daemon to use connected hosts",
        ));
    }
    let mut client = client.into_inner();
    let result = execute(&mut client, operation, args).await;
    client.close().await;
    let hosts = result?;
    let value = if operation == "ls" {
        json!(hosts)
    } else {
        json!(hosts[0])
    };
    print_output(&value, QuietId::Field("registrationId"), || {
        if operation == "inspect" {
            println!("{value:#}");
            return;
        }
        print_table(
            &[
                ("ID", 0),
                ("LABEL", 0),
                ("SERVER", 0),
                ("ENABLED", 0),
                ("STATUS", 0),
                ("SOURCE", 0),
            ],
            &hosts.iter().map(cells).collect::<Vec<_>>(),
        );
    })
}

fn cells(host: &ConnectedHost) -> Vec<String> {
    vec![
        host.registration_id.clone(),
        host.label.0.clone().unwrap_or_default(),
        host.server_id.0.clone().unwrap_or_default(),
        host.enabled.to_string(),
        json!(host.status).as_str().unwrap_or_default().to_owned(),
        format!("{}/{}", host.source.id, host.source.key),
    ]
}

fn metadata(args: &ArgMatches) -> Result<HostMetadata, CliError> {
    args.get_many::<String>("meta")
        .into_iter()
        .flatten()
        .map(|entry| {
            entry
                .split_once('=')
                .filter(|(key, _)| !key.is_empty())
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .ok_or_else(|| CliError::new("invalid_metadata", "Metadata must use key=value"))
        })
        .collect()
}

/// What `update`, `enable` and `disable` change of `host`.
fn patch(
    operation: &str,
    args: &ArgMatches,
    host: ConnectedHost,
) -> Result<HostsUpdatePatch, CliError> {
    if operation != "update" {
        return Ok(HostsUpdatePatch {
            enabled: Some(operation == "enable"),
            ..Default::default()
        });
    }
    let added = metadata(args)?;
    let removed = args
        .get_many::<String>("remove-meta")
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let metadata = (!added.is_empty() || !removed.is_empty()).then(|| {
        let mut metadata = host.metadata;
        metadata.extend(added);
        metadata.retain(|key, _| !removed.contains(&key));
        metadata
    });
    Ok(HostsUpdatePatch {
        label: match args.get_one::<String>("label") {
            None => OptionalNullable::Missing,
            Some(label) if label.is_empty() => OptionalNullable::Null,
            Some(label) => OptionalNullable::Value(label.clone()),
        },
        metadata,
        enabled: None,
        connection: args.get_one::<String>("connection").cloned(),
        replace_identity: args.get_flag("replace-identity").then_some(true),
    })
}

/// Every operation except `ls` returns the one host.
async fn execute(
    client: &mut DaemonClient,
    operation: &str,
    args: &ArgMatches,
) -> Result<Vec<ConnectedHost>, CliError> {
    if operation == "add" {
        let input = HostsAddInput {
            connection: args
                .get_one::<String>("connection")
                .cloned()
                .unwrap_or_default(),
            label: args.get_one::<String>("label").cloned(),
            metadata: Some(metadata(args)?),
            source_key: None,
        };
        return Ok(vec![client.hosts_add(input).await?.host]);
    }
    let mut hosts = client.hosts_list(false).await?.directory.hosts;
    if operation == "ls" {
        return Ok(hosts);
    }
    let id = args
        .get_one::<String>("registration-id")
        .expect("required registration id");
    hosts.retain(|host| host.registration_id == *id);
    let Some(host) = hosts.pop() else {
        return Err(CliError::new(
            "host_unknown",
            format!("Unknown registration {id}"),
        ));
    };
    match operation {
        "inspect" => Ok(vec![host]),
        "rm" => {
            client.hosts_remove(id).await?;
            Ok(vec![host])
        }
        _ => {
            let patch = patch(operation, args, host)?;
            Ok(vec![client.hosts_update(id, patch).await?.host])
        }
    }
}
