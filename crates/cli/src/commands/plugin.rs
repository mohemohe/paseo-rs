use clap::{Arg, ArgAction, Command};
use paseo_core::paths::{looks_like_definite_windows_path, resolve_path_string};
use paseo_protocol::{
    NonEmptyString, PluginId, PluginIdRequestPayload, PluginListItem, PluginListRequestPayload,
    PluginLogEntry, PluginLogsGetRequestPayload, PluginSetRequiredRequestPayload,
    PluginSourceIdentity, PluginSourceInstallRequestPayload, PluginStatus, SessionInboundMessage,
    SessionOutboundMessage,
};

use crate::client::new_request_id;
use crate::commands::daemon::live_lock;
use crate::commands::daemon_request;
use crate::home::{DaemonTarget, GlobalOptions, expand_user_path, select_daemon_target};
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
            Command::new("init")
                .about("Create a typecheckable local plugin")
                .arg(Arg::new("directory").required(true))
                .arg(
                    Arg::new("id")
                        .long("id")
                        .help("Manifest plugin ID (defaults to the directory name)"),
                )
                .arg(
                    Arg::new("server-only")
                        .long("server-only")
                        .action(ArgAction::SetTrue)
                        .help("Create a server-only plugin without client UI files or React dependencies"),
                ),
        )
        .subcommand(
            Command::new("install")
                .visible_alias("add")
                .arg(
                    Arg::new("path")
                        .long("path")
                        .help("Legacy form of the :plugin/path source suffix"),
                )
                .arg(
                    Arg::new("ref")
                        .long("ref")
                        .help("Git branch, tag, or commit"),
                )
                .about("Trust and install a plugin from a registry, directory, Git repository, or npm package")
                .arg(Arg::new("source").index(1).required(true).help(
                    "Registry owner/slug or host/owner/slug, host directory, explicit git:owner/repo or Git URL, or npm: source",
                ))
                .arg(
                    Arg::new("id")
                        .long("id")
                        .value_name("id")
                        .help("Runtime plugin ID (defaults to paseo-plugin.json id)")
                        .num_args(1)
                        .action(ArgAction::Set),
                ),
        )
        .subcommand(super::plugin_update::command());
    for (name, about) in [
        (
            "require",
            "Mark a plugin as required for the daemon to start and stay running",
        ),
        ("unrequire", "Clear the required flag from a plugin"),
    ] {
        plugin = plugin.subcommand(
            Command::new(name)
                .about(about)
                .arg(Arg::new("id").index(1).required(true))
                .arg(
                    Arg::new("offline")
                        .long("offline")
                        .action(ArgAction::SetTrue)
                        .help("Edit local config.json directly when the daemon is stopped"),
                ),
        );
    }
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
        Some(("init", args)) => super::plugin_scaffold::init(
            args.get_one::<String>("directory")
                .expect("required directory"),
            args.get_one::<String>("id").map(String::as_str),
            args.get_flag("server-only"),
        ),
        Some((name @ ("require" | "unrequire"), args)) => {
            set_required(
                required_id(args)?,
                name == "require",
                args.get_flag("offline"),
                global,
            )
            .await
        }
        Some(("install", submatches)) => install(submatches, global).await,
        Some(("update", submatches)) => super::plugin_update::run(submatches, global).await,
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
    let source = source_reference(
        source,
        matches.get_one::<String>("path").map(String::as_str),
    )?;
    let git_ref = matches
        .get_one::<String>("ref")
        .map(|value| NonEmptyString::new(value.as_str()))
        .transpose()
        .map_err(|error| CliError::new("INVALID_OPTIONS", error))?;
    let id = matches
        .get_one::<String>("id")
        .map(|id| validated_plugin_id(id))
        .transpose()?;
    let request_id = new_request_id();
    let message =
        SessionInboundMessage::PluginSourceInstall(Box::new(PluginSourceInstallRequestPayload {
            request_id: request_id.clone(),
            source,
            id,
            r#ref: git_ref,
            plugin_path: None,
        }));
    let response = daemon_request(global, message, &request_id).await?;
    let SessionOutboundMessage::PluginSourceInstallResponse { payload } = response else {
        return Err(unexpected_response("plugin.source.install.response"));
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

async fn set_required(
    plugin_id: &str,
    required: bool,
    offline: bool,
    global: &GlobalOptions,
) -> Result<(), CliError> {
    let plugin_id = validated_plugin_id(plugin_id)?;
    let target = select_daemon_target(global, false)?;
    if offline {
        let DaemonTarget::Instance { home } = &target else {
            return Err(CliError::new(
                "LOCAL_OPERATION",
                "Offline plugin configuration requires a local daemon (--home), not --host",
            ));
        };
        return set_required_offline(home, &plugin_id, required);
    }
    let mut client = match super::agent::connect(global).await {
        Ok(client) => client,
        Err(error) => {
            if let DaemonTarget::Instance { home } = &target
                && matches!(live_lock(home), Ok(None))
            {
                let subcommand = if required { "require" } else { "unrequire" };
                return Err(CliError::new(
                    "DAEMON_NOT_RUNNING",
                    format!(
                        "Daemon is not running. Pass --offline to edit config.json directly: paseo plugin {subcommand} {plugin_id} --offline"
                    ),
                ));
            }
            return Err(error);
        }
    };
    let supported = client
        .server_info()
        .features
        .as_ref()
        .and_then(|features| features.get("pluginRequired"))
        == Some(&serde_json::Value::Bool(true));
    let result = if supported {
        let request_id = new_request_id();
        let message =
            SessionInboundMessage::PluginSetRequired(Box::new(PluginSetRequiredRequestPayload {
                request_id: request_id.clone(),
                plugin_id,
                required,
            }));
        client
            .request(message, &request_id)
            .await
            .map_err(crate::client::ClientError::into_cli_error)
    } else {
        Err(CliError::new(
            "DAEMON_UPDATE_REQUIRED",
            "Update the host to configure required plugins.",
        ))
    };
    client.close().await;
    let SessionOutboundMessage::PluginSetRequiredResponse { payload } = result? else {
        return Err(unexpected_response("plugin.set_required.response"));
    };
    print_plugin(&payload.plugin)
}

fn set_required_offline(
    home: &std::path::Path,
    plugin_id: &PluginId,
    required: bool,
) -> Result<(), CliError> {
    if live_lock(home)?.is_some() {
        return Err(CliError::new(
            "DAEMON_RUNNING",
            "Daemon is running; omit --offline to update the running daemon.",
        ));
    }
    let config_error = |error: paseo_core::ConfigError| CliError::unknown(error.to_string());
    let id = plugin_id.as_str();
    let mut config = paseo_core::read_persisted_config(home, true).map_err(config_error)?;
    let Some(source) = config
        .plugins
        .as_mut()
        .and_then(|plugins| plugins.get_mut(id))
    else {
        return Err(CliError::new(
            "PLUGIN_NOT_FOUND",
            format!("Plugin is not configured: {id}"),
        ));
    };
    source.required = required.then_some(true);
    let (path, enabled) = (source.path.clone(), source.enabled != Some(false));
    paseo_core::save_persisted_config(home, &config).map_err(config_error)?;
    let value =
        serde_json::json!({"id": id, "path": path, "enabled": enabled, "required": required});
    print_output(&value, QuietId::Field("id"), || {
        print_table(
            &[
                ("PLUGIN", 20),
                ("ENABLED", 8),
                ("REQUIRED", 9),
                ("DIRECTORY", 40),
            ],
            &[vec![
                id.to_owned(),
                yes_no(enabled).to_owned(),
                yes_no(required).to_owned(),
                path.clone(),
            ]],
        );
    })
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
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

pub(super) fn json_output_error(error: serde_json::Error) -> CliError {
    CliError::unknown(format!("failed to render JSON output: {error}"))
}

pub(super) fn validated_plugin_id(value: &str) -> Result<PluginId, CliError> {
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

fn portable_plugin_path(path: &str) -> bool {
    path == "."
        || (!path.contains(':')
            && path
                .split(['/', '\\'])
                .all(|part| !matches!(part, "" | "." | "..")))
}

/// A directory is resolved here, since only this side knows the caller's directory. The daemon
/// parses every other source.
fn source_reference(source: &str, legacy_path: Option<&str>) -> Result<NonEmptyString, CliError> {
    let (base, suffix) = match source.rsplit_once(':') {
        Some((base, path)) if portable_plugin_path(path) => (base, Some(path)),
        _ => (source, None),
    };
    let (mut resolved, suffix) = if looks_like_directory_source(base) {
        (resolve_plugin_directory(base), suffix)
    } else {
        (source.to_owned(), None)
    };
    for path in suffix.into_iter().chain(legacy_path) {
        if !portable_plugin_path(path) {
            return Err(CliError::new(
                "INVALID_OPTIONS",
                "Plugin path must be a portable path relative to the repository",
            ));
        }
        resolved.push(':');
        resolved.push_str(path);
    }
    NonEmptyString::new(resolved).map_err(|error| CliError::new("INVALID_OPTIONS", error))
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

pub(super) fn unexpected_response(expected: &str) -> CliError {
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
                yes_no(plugin.enabled).to_owned(),
                yes_no(plugin.required == Some(true)).to_owned(),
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

    #[test]
    fn plugin_source_resolves_base_before_adding_suffix() {
        let expected = format!("{}:plugins/demo", resolve_path_string("."));
        assert_eq!(
            source_reference(".:plugins/demo", None).unwrap().as_str(),
            expected
        );
        assert_eq!(
            source_reference(".", Some("plugins/demo"))
                .unwrap()
                .as_str(),
            expected
        );
        for source in [
            r"C:\repo",
            r"C:\repo:plugins\demo",
            "/repo:.",
            "/repo:../bad",
        ] {
            assert_eq!(source_reference(source, None).unwrap().as_str(), source);
        }
        for source in [
            "acme/plugin",
            "git:acme/plugin:plugins/demo",
            "npm:@acme/plugin@^1",
            "git@example.org:acme/plugin.git",
            "https://example.org/acme/plugin.git",
        ] {
            assert_eq!(source_reference(source, None).unwrap().as_str(), source);
            assert_eq!(
                source_reference(source, Some("demo")).unwrap().as_str(),
                format!("{source}:demo")
            );
        }
        for path in ["", "/abs", "../bad", "a//b", "a:bad", r"a\..\b"] {
            assert!(source_reference(".", Some(path)).is_err());
        }
    }
}
