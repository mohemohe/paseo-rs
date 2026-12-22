//! `plugin update` (upstream `commands/plugin/update.ts`): show what would change, ask, apply.
use std::collections::HashMap;
use std::io::{self, BufRead, IsTerminal, Write};

use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_protocol::{
    PluginId, PluginSourceUpdateApplyRequestPayload, PluginSourceUpdatePreviewRequestPayload,
    PluginUpdatePreview, PluginUpdatePreviewOutcome, SessionInboundMessage, SessionOutboundMessage,
};
use serde_json::{Value, json};

use super::plugin::{json_output_error, unexpected_response, validated_plugin_id};
use crate::client::new_request_id;
use crate::commands::daemon_request;
use crate::home::GlobalOptions;
use crate::output::{CliError, QuietId, output_options, print_output, print_table};

pub fn command() -> Command {
    let flag = |name: &'static str, help: &'static str| {
        Arg::new(name)
            .long(name)
            .help(help)
            .action(ArgAction::SetTrue)
    };
    Command::new("update")
        .about("Review and update installed plugins")
        .arg(Arg::new("id").index(1).required(false))
        .arg(flag("all", "Review all configured plugins"))
        .arg(flag("check", "Show available updates without installing"))
        .arg(flag("yes", "Apply displayed updates without asking"))
        .arg(
            Arg::new("ref")
                .long("ref")
                .help("Apply a Git branch, tag, or commit without asking"),
        )
        .arg(
            Arg::new("version")
                .long("version")
                .help("Apply an npm version, tag, or range without asking"),
        )
}

pub async fn run(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let all = matches.get_flag("all");
    let plugin_id = matches
        .get_one::<String>("id")
        .map(|id| validated_plugin_id(id))
        .transpose()?;
    let target = update_target(
        plugin_id.as_ref(),
        all,
        matches.get_one::<String>("ref"),
        matches.get_one::<String>("version"),
    )?;
    let explicit = target.is_some();
    let structured = output_options().structured();

    let previews = preview(plugin_id.clone(), target, global).await?;
    if !structured {
        eprint!("{}", format_previews(&previews));
    }
    let proposals: Vec<Value> = previews
        .iter()
        .filter_map(|item| item.proposal.clone())
        .collect();
    let mut rows = previews
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(json_output_error)?;
    if !matches.get_flag("check") && !proposals.is_empty() {
        if matches.get_flag("yes") || explicit || confirm(plugin_id.as_ref(), structured)? {
            let mut applied = apply(proposals, global).await?;
            for row in &mut rows {
                if let Some(result) = row["id"].as_str().and_then(|id| applied.remove(id)) {
                    *row = result;
                }
            }
        } else {
            for row in rows.iter_mut().filter(|row| row.get("proposal").is_some()) {
                *row = json!({"id": row["id"], "outcome": "declined"});
            }
        }
    }

    let failed = rows.iter().any(|row| row["outcome"] == "error");
    let value = Value::Array(rows);
    print_output(&value, QuietId::Field("id"), || print_outcomes(&value))?;
    if failed {
        // Each row names its own error, so nothing more is printed.
        io::stdout().flush().ok();
        std::process::exit(1);
    }
    Ok(())
}

fn update_target(
    plugin_id: Option<&PluginId>,
    all: bool,
    git_ref: Option<&String>,
    version: Option<&String>,
) -> Result<Option<Value>, CliError> {
    let invalid = |message: &str| Err(CliError::new("INVALID_OPTIONS", message));
    if plugin_id.is_some() == all {
        return invalid("Choose one plugin ID or pass --all");
    }
    let target = match (git_ref, version) {
        (Some(_), Some(_)) => return invalid("Choose --ref or --version, not both"),
        (Some(git_ref), None) => json!({"kind": "git", "ref": git_ref}),
        (None, Some(version)) => json!({"kind": "npm", "version": version}),
        (None, None) => return Ok(None),
    };
    if all {
        return invalid("An explicit target requires one plugin ID, without --all");
    }
    Ok(Some(target))
}

async fn preview(
    plugin_id: Option<PluginId>,
    target: Option<Value>,
    global: &GlobalOptions,
) -> Result<Vec<PluginUpdatePreview>, CliError> {
    let request_id = new_request_id();
    let message = SessionInboundMessage::PluginSourceUpdatePreview(Box::new(
        PluginSourceUpdatePreviewRequestPayload {
            request_id: request_id.clone(),
            plugin_id,
            target,
        },
    ));
    match daemon_request(global, message, &request_id).await? {
        SessionOutboundMessage::PluginUpdatePreviewResponse { payload } => Ok(payload.plugins),
        _ => Err(unexpected_response("plugin.source.update.preview.response")),
    }
}

async fn apply(
    proposals: Vec<Value>,
    global: &GlobalOptions,
) -> Result<HashMap<String, Value>, CliError> {
    let request_id = new_request_id();
    let message = SessionInboundMessage::PluginSourceUpdateApply(Box::new(
        PluginSourceUpdateApplyRequestPayload {
            request_id: request_id.clone(),
            proposals,
        },
    ));
    let SessionOutboundMessage::PluginUpdateApplyResponse { payload } =
        daemon_request(global, message, &request_id).await?
    else {
        return Err(unexpected_response("plugin.source.update.apply.response"));
    };
    payload
        .plugins
        .iter()
        .map(|item| {
            let value = serde_json::to_value(item).map_err(json_output_error)?;
            Ok((item.id.as_str().to_owned(), value))
        })
        .collect()
}

fn confirm(plugin_id: Option<&PluginId>, structured: bool) -> Result<bool, CliError> {
    if structured || !io::stdin().is_terminal() {
        return Err(CliError::new(
            "CONFIRMATION_REQUIRED",
            "Confirmation required; rerun with --yes.",
        ));
    }
    match plugin_id {
        Some(id) => eprint!("Update {}? [y/N] ", id.as_str()),
        None => eprint!("Update these plugins? [y/N] "),
    }
    let mut answer = String::new();
    let read = io::stdin().lock().read_line(&mut answer);
    Ok(read.is_ok() && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

fn format_previews(items: &[PluginUpdatePreview]) -> String {
    let field = |value: &Option<Value>, name: &str| {
        value
            .as_ref()
            .and_then(|value| value.get(name)?.as_str().map(str::to_owned))
    };
    items
        .iter()
        .map(|item| {
            let current =
                field(&item.current, "currentRevision").unwrap_or_else(|| "unknown".to_owned());
            let target = field(&item.target, "commit")
                .or_else(|| field(&item.target, "version"))
                .unwrap_or_else(|| "unknown".to_owned());
            let text = match item.outcome {
                PluginUpdatePreviewOutcome::Update => format!("{current} → {target}"),
                PluginUpdatePreviewOutcome::Current => format!("up to date ({current})"),
                PluginUpdatePreviewOutcome::InstalledNewer => format!(
                    "installed {current} is newer than latest {target}; keeping installed version"
                ),
                PluginUpdatePreviewOutcome::Local => {
                    "local directory; use Reload after editing".to_owned()
                }
                PluginUpdatePreviewOutcome::Error => item
                    .error
                    .clone()
                    .unwrap_or_else(|| "Check failed".to_owned()),
            };
            let links: String = item
                .links
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|link| format!("Review: {link}\n"))
                .collect();
            format!("{}: {text}\n{links}", item.id.as_str())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn print_outcomes(value: &Value) {
    let rows: Vec<Vec<String>> = value
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_owned);
            vec![
                text(row.get("id")).unwrap_or_default(),
                text(row.get("outcome")).unwrap_or_default(),
                text(row.get("error"))
                    .or_else(|| text(row.get("warning")))
                    .or_else(|| text(row.pointer("/plugin/installation/currentRevision")))
                    .unwrap_or_default(),
            ]
        })
        .collect();
    print_table(&[("PLUGIN", 24), ("RESULT", 18), ("DETAIL", 50)], &rows);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_needs_one_plugin_and_one_kind() {
        let id = PluginId::new("example").unwrap();
        let main = "main".to_owned();
        assert!(update_target(None, false, None, None).is_err());
        assert!(update_target(Some(&id), true, None, None).is_err());
        assert!(update_target(None, true, Some(&main), None).is_err());
        assert!(update_target(Some(&id), false, Some(&main), Some(&main)).is_err());
        assert_eq!(update_target(None, true, None, None).unwrap(), None);
        assert_eq!(
            update_target(Some(&id), false, Some(&main), None).unwrap(),
            Some(json!({"kind": "git", "ref": "main"}))
        );
        assert_eq!(
            update_target(Some(&id), false, None, Some(&main)).unwrap(),
            Some(json!({"kind": "npm", "version": "main"}))
        );
    }
}
