use clap::{Arg, ArgAction, Command};
use paseo_core::paths::{looks_like_definite_windows_path, resolve_path_string};
use paseo_protocol::{
    NonEmptyString, PluginDirectoryInstallRequestPayload, PluginId, PluginIdRequestPayload,
    PluginListItem, PluginListRequestPayload, PluginLogEntry, PluginLogsGetRequestPayload,
    PluginSourceIdentity, PluginStatus, SessionInboundMessage, SessionOutboundMessage,
};

use crate::client::new_request_id;
use crate::commands::daemon_request;
use crate::home::{GlobalOptions, expand_user_path};
use crate::output::{CliError, QuietId, print_output, print_table};

pub fn command() -> Command {
    let mut plugin = Command::new("plugin")
        .about("Manage trusted, unsandboxed plugins")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("ls")
                .about("List configured plugins")
                .arg(Arg::new("id").index(1).required(false)),
        )
        .subcommand(
            Command::new("logs")
                .about("Show recent plugin output")
                .arg(Arg::new("id").index(1).required(true)),
        )
        .subcommand(
            Command::new("install")
                .about("Trust and install a plugin from a local directory")
                .arg(Arg::new("source").index(1).required(true))
                .arg(
                    Arg::new("id")
                        .long("id")
                        .value_name("id")
                        .help("Runtime plugin ID (defaults to paseo-plugin.json id)")
                        .num_args(1)
                        .action(ArgAction::Set),
                ),
        );
    for action in ["enable", "disable", "reload", "remove"] {
        plugin = plugin.subcommand(
            Command::new(action)
                .about(format!("{action} a plugin"))
                .arg(Arg::new("id").index(1).required(true)),
        );
    }
    plugin
}

pub async fn run(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    match matches.subcommand() {
        Some(("ls", submatches)) => {
            list(
                submatches.get_one::<String>("id").map(String::as_str),
                global,
            )
            .await
        }
        Some(("logs", submatches)) => logs(required_id(submatches)?, global).await,
        Some(("install", submatches)) => install(submatches, global).await,
        Some(("enable", submatches)) => {
            mutate(required_id(submatches)?, global, Mutation::Enable).await
        }
        Some(("disable", submatches)) => {
            mutate(required_id(submatches)?, global, Mutation::Disable).await
        }
        Some(("reload", submatches)) => {
            mutate(required_id(submatches)?, global, Mutation::Reload).await
        }
        Some(("remove", submatches)) => remove(required_id(submatches)?, global).await,
        _ => Err(CliError::unknown("unknown plugin subcommand")),
    }
}

fn required_id(matches: &clap::ArgMatches) -> Result<&str, CliError> {
    matches
        .get_one::<String>("id")
        .map(String::as_str)
        .ok_or_else(|| CliError::new("INVALID_OPTIONS", "plugin id is required"))
}

async fn list(plugin_id: Option<&str>, global: &GlobalOptions) -> Result<(), CliError> {
    let plugins = match plugin_id {
        Some(id) => vec![fetch_plugin(id, global).await?],
        None => fetch_plugins(global).await?,
    };
    let value = serde_json::to_value(&plugins).map_err(json_output_error)?;
    print_output(&value, QuietId::Field("id"), || {
        print_plugin_table(&plugins)
    })
}

async fn fetch_plugins(global: &GlobalOptions) -> Result<Vec<PluginListItem>, CliError> {
    let request_id = new_request_id();
    let message = SessionInboundMessage::PluginList(Box::new(PluginListRequestPayload {
        request_id: request_id.clone(),
    }));
    let response = daemon_request(global, message, &request_id).await?;
    let SessionOutboundMessage::PluginListResponse { payload } = response else {
        return Err(unexpected_response("plugin.list.response"));
    };
    Ok(payload.plugins)
}

async fn fetch_plugin(plugin_id: &str, global: &GlobalOptions) -> Result<PluginListItem, CliError> {
    fetch_plugins(global)
        .await?
        .into_iter()
        .find(|plugin| plugin.id.as_str() == plugin_id)
        .ok_or_else(|| {
            CliError::new(
                "PLUGIN_NOT_FOUND",
                format!("Plugin is not configured: {plugin_id}"),
            )
        })
}

async fn logs(plugin_id: &str, global: &GlobalOptions) -> Result<(), CliError> {
    let plugin_id = validated_plugin_id(plugin_id)?;
    let request_id = new_request_id();
    let message = SessionInboundMessage::PluginLogsGet(Box::new(PluginLogsGetRequestPayload {
        request_id: request_id.clone(),
        plugin_id,
    }));
    let response = daemon_request(global, message, &request_id).await?;
    let SessionOutboundMessage::PluginLogsGetResponse { payload } = response else {
        return Err(unexpected_response("plugin.logs.get.response"));
    };
    let entries = payload.entries;
    let value = serde_json::to_value(&entries).map_err(json_output_error)?;
    let sequences = entries
        .iter()
        .map(|entry| entry.sequence.to_string())
        .collect();
    print_output(&value, QuietId::Values(sequences), || {
        print_log_table(&entries)
    })
}

async fn install(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    eprintln!(
        "Trusting plugin code: server code and preparation commands run unsandboxed on the daemon host; client code runs inside Paseo. Dependencies and future updates are part of the codebase you trust."
    );
    let source = matches
        .get_one::<String>("source")
        .map(String::as_str)
        .ok_or_else(|| CliError::new("INVALID_OPTIONS", "plugin source is required"))?;
    if looks_like_remote_source(source) {
        return Err(CliError::new(
            "REMOTE_PLUGIN_SOURCE_UNSUPPORTED",
            "remote plugin sources are not supported; install a local directory",
        ));
    }
    let directory = resolve_plugin_directory(source);
    let path =
        NonEmptyString::new(directory).map_err(|error| CliError::new("INVALID_OPTIONS", error))?;
    let id = matches
        .get_one::<String>("id")
        .map(|id| validated_plugin_id(id))
        .transpose()?;
    let request_id = new_request_id();
    let message = SessionInboundMessage::PluginDirectoryInstall(Box::new(
        PluginDirectoryInstallRequestPayload {
            request_id: request_id.clone(),
            path,
            id,
        },
    ));
    let response = daemon_request(global, message, &request_id).await?;
    let SessionOutboundMessage::PluginDirectoryInstallResponse { payload } = response else {
        return Err(unexpected_response("plugin.directory.install.response"));
    };
    print_plugin(&payload.plugin)
}

#[derive(Clone, Copy)]
enum Mutation {
    Enable,
    Disable,
    Reload,
}

async fn mutate(
    plugin_id: &str,
    global: &GlobalOptions,
    mutation: Mutation,
) -> Result<(), CliError> {
    let plugin_id = validated_plugin_id(plugin_id)?;
    let request_id = new_request_id();
    let payload = PluginIdRequestPayload {
        request_id: request_id.clone(),
        plugin_id,
    };
    let message = match mutation {
        Mutation::Enable => SessionInboundMessage::PluginEnable(Box::new(payload)),
        Mutation::Disable => SessionInboundMessage::PluginDisable(Box::new(payload)),
        Mutation::Reload => SessionInboundMessage::PluginReload(Box::new(payload)),
    };
    let response = daemon_request(global, message, &request_id).await?;
    let payload = match (mutation, response) {
        (Mutation::Enable, SessionOutboundMessage::PluginEnableResponse { payload })
        | (Mutation::Disable, SessionOutboundMessage::PluginDisableResponse { payload })
        | (Mutation::Reload, SessionOutboundMessage::PluginReloadResponse { payload }) => *payload,
        _ => return Err(unexpected_response("plugin mutation response")),
    };
    print_plugin(&payload.plugin)
}

async fn remove(plugin_id: &str, global: &GlobalOptions) -> Result<(), CliError> {
    let mut plugin = fetch_plugin(plugin_id, global).await?;
    let plugin_id = plugin.id.clone();
    let request_id = new_request_id();
    let message = SessionInboundMessage::PluginRemove(Box::new(PluginIdRequestPayload {
        request_id: request_id.clone(),
        plugin_id,
    }));
    let response = daemon_request(global, message, &request_id).await?;
    let SessionOutboundMessage::PluginRemoveResponse { .. } = response else {
        return Err(unexpected_response("plugin.remove.response"));
    };
    plugin.enabled = false;
    plugin.status = PluginStatus::Disabled;
    print_plugin(&plugin)
}

fn print_plugin(plugin: &PluginListItem) -> Result<(), CliError> {
    let value = serde_json::to_value(plugin).map_err(json_output_error)?;
    print_output(&value, QuietId::Field("id"), || {
        print_plugin_table(std::slice::from_ref(plugin));
    })
}

fn json_output_error(error: serde_json::Error) -> CliError {
    CliError::unknown(format!("failed to render JSON output: {error}"))
}

fn validated_plugin_id(value: &str) -> Result<PluginId, CliError> {
    PluginId::new(value).map_err(|error| CliError::new("INVALID_OPTIONS", error))
}

fn resolve_plugin_directory(source: &str) -> String {
    let expanded = expand_user_path(source);
    if expanded.starts_with(['/', '\\']) || looks_like_definite_windows_path(&expanded) {
        expanded
    } else {
        resolve_path_string(&expanded)
    }
}

fn looks_like_remote_source(source: &str) -> bool {
    !looks_like_directory_source(source.trim())
}

fn looks_like_directory_source(source: &str) -> bool {
    if source.is_empty() {
        return false;
    }
    if source == "."
        || source == ".."
        || source.starts_with("./")
        || source.starts_with(".\\")
        || source.starts_with("../")
        || source.starts_with("..\\")
        || source.starts_with('/')
        || source.starts_with('~')
        || source.starts_with("\\\\")
    {
        return true;
    }
    let bytes = source.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}

fn unexpected_response(expected: &str) -> CliError {
    CliError::new(
        "DAEMON_PROTOCOL_ERROR",
        format!("expected {expected} from daemon"),
    )
}

fn format_identity(identity: &PluginSourceIdentity) -> String {
    let (kind, name, path, registry) = match identity {
        PluginSourceIdentity::Directory { path } => return path.clone(),
        PluginSourceIdentity::Git {
            remote,
            plugin_path,
            registry,
        } => ("git", remote, plugin_path, registry),
        PluginSourceIdentity::Npm {
            package_name,
            plugin_path,
            registry,
        } => ("npm", package_name, plugin_path, registry),
    };
    if let Some(registry) = registry
        && let Ok(uri) = registry
            .url
            .parse::<tokio_tungstenite::tungstenite::http::Uri>()
        && let Some(host) = uri.host()
    {
        let host = host.to_ascii_lowercase();
        return match (uri.scheme_str(), uri.port_u16()) {
            (Some("http"), Some(80)) | (Some("https"), Some(443)) | (_, None) => {
                format!("{host}/{}", registry.id)
            }
            (_, Some(port)) => format!("{host}:{port}/{}", registry.id),
        };
    }
    if path == "." {
        format!("{kind}:{name}")
    } else {
        format!("{kind}:{name}:{path}")
    }
}

fn print_plugin_table(plugins: &[PluginListItem]) {
    let rows = plugins
        .iter()
        .map(|plugin| {
            let installation = plugin.installation.as_ref();
            vec![
                plugin.id.as_str().to_owned(),
                plugin_status(plugin.status).to_owned(),
                if plugin.enabled { "yes" } else { "no" }.to_owned(),
                "no".to_owned(), // The 0.20.3 protocol omits required.
                installation
                    .map(|i| format_identity(&i.identity))
                    .unwrap_or_else(|| "-".to_owned()),
                installation
                    .and_then(|i| i.current_revision.as_deref())
                    .unwrap_or("-")
                    .to_owned(),
                plugin.path.clone(),
                plugin.error.clone().unwrap_or_default(),
            ]
        })
        .collect::<Vec<_>>();
    print_table(
        &[
            ("PLUGIN", 20),
            ("STATUS", 10),
            ("ENABLED", 8),
            ("REQUIRED", 9),
            ("SOURCE", 40),
            ("REVISION", 16),
            ("DIRECTORY", 40),
            ("ERROR", 40),
        ],
        &rows,
    );
}

fn print_log_table(entries: &[PluginLogEntry]) {
    let rows = entries
        .iter()
        .map(|entry| {
            vec![
                entry.timestamp.to_string(),
                match entry.stream {
                    paseo_protocol::PluginLogStream::Stdout => "stdout",
                    paseo_protocol::PluginLogStream::Stderr => "stderr",
                }
                .to_owned(),
                entry.message.clone(),
            ]
        })
        .collect::<Vec<_>>();
    print_table(&[("TIME", 24), ("STREAM", 8), ("MESSAGE", 80)], &rows);
}

fn plugin_status(status: PluginStatus) -> &'static str {
    match status {
        PluginStatus::Running => "running",
        PluginStatus::Disabled => "disabled",
        PluginStatus::Failed => "failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_directories_preserve_absolute_paths_across_platforms() {
        for input in ["/a/../foo", r"C:\x", "C:/x", r"\\server\share"] {
            assert!(looks_like_directory_source(input));
            assert_eq!(resolve_plugin_directory(input), input);
        }
        assert_eq!(
            resolve_plugin_directory("./foo"),
            resolve_path_string("./foo")
        );
        assert_eq!(resolve_plugin_directory("~/foo"), expand_user_path("~/foo"));
    }
}
