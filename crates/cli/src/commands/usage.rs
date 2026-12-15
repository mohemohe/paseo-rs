use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_protocol::UsageListReportsRequestPayload;
use serde_json::{Value, json};

use crate::client::{ClientError, DEFAULT_REQUEST_TIMEOUT, DaemonClient, new_request_id};
use crate::home::{GlobalOptions, resolve_connection_target, select_daemon_target};
use crate::output::{CliError, QuietId, print_output, print_table};

pub fn command() -> Command {
    Command::new("usage")
        .about("Show account usage reports")
        .arg(
            Arg::new("agent")
                .long("agent")
                .value_name("id")
                .global(true)
                .help(
                    "Show account quota associated with this agent (not agent token consumption)",
                ),
        )
        .arg(
            Arg::new("refresh")
                .long("refresh")
                .global(true)
                .action(ArgAction::SetTrue)
                .help("Refresh usage instead of using the host cache"),
        )
        .subcommand(Command::new("ls").about("List account quotas and balances"))
        .subcommand(
            Command::new("inspect")
                .about("Show a complete account usage report")
                .arg(
                    Arg::new("report-id")
                        .value_name("report-id")
                        .required(true)
                        .help("Exact opaque Report ID"),
                ),
        )
}

pub async fn run(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let id = matches
        .subcommand_matches("inspect")
        .and_then(|args| args.get_one::<String>("report-id"))
        .map(String::as_str);
    let agent = matches.get_one::<String>("agent");
    if id.is_some() && agent.is_some() {
        return Err(CliError::new(
            "INVALID_OPTIONS",
            "--agent cannot be combined with usage inspect. Use usage ls --agent <id> for agent account usage, or usage inspect <report-id> for an exact report.",
        ));
    }
    let target = select_daemon_target(global, false)?;
    let connection = resolve_connection_target(&target)?;
    let mut client = DaemonClient::connect(
        &connection.listen,
        &connection.client_home,
        DEFAULT_REQUEST_TIMEOUT,
    )
    .await
    .map_err(ClientError::into_cli_error)?;
    let result = query(&mut client, agent.cloned(), id, matches.get_flag("refresh")).await;
    client.close().await;
    let data = result?;
    print_output(&data, QuietId::Field("id"), || {
        if let Some(entries) = data.as_array() {
            list(entries)
        } else {
            println!("{}", inspect(&data))
        }
    })
}

async fn query(
    client: &mut DaemonClient,
    agent_id: Option<String>,
    id: Option<&str>,
    refresh: bool,
) -> Result<Value, CliError> {
    if !client.supports_usage_sources() {
        return Err(CliError::new(
            "UNSUPPORTED_HOST",
            "Update the host to use usage reports.",
        ));
    }
    // Discover accounts before selecting an opaque report ID, even on refresh.
    let reports = client
        .list_usage_reports(UsageListReportsRequestPayload {
            request_id: new_request_id(),
            agent_id,
            report_ids: None,
            force_refresh: (id.is_none() && refresh).then_some(true),
        })
        .await
        .map_err(ClientError::into_cli_error)?;
    let Some(id) = id else {
        return Ok(json!(reports));
    };
    let mut entry = reports.into_iter().find(|r| r.id == id);
    if entry.is_none() || refresh {
        entry = client
            .list_usage_reports(UsageListReportsRequestPayload {
                request_id: new_request_id(),
                agent_id: None,
                report_ids: Some(vec![id.to_owned()]),
                force_refresh: refresh.then_some(true),
            })
            .await
            .map_err(ClientError::into_cli_error)?
            .into_iter()
            .find(|r| r.id == id);
    }
    entry
        .map(|r| json!(r))
        .ok_or_else(|| CliError::new("REPORT_NOT_FOUND", format!("Unknown usage report: {id}")))
}

fn value(v: &Value) -> String {
    match v {
        Value::Null => "-".into(),
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_f64() => n.as_f64().unwrap().to_string(),
        _ => v.to_string(),
    }
}
fn items(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}
fn percent(v: &Value) -> String {
    if v.is_null() {
        "-".into()
    } else {
        format!("{}%", value(v))
    }
}
fn failure(r: &Value) -> String {
    match r["status"].as_str() {
        Some("not_fetched") => "Not fetched yet. Run with --refresh to fetch it.".into(),
        Some("error") => retry(r, "error"),
        Some("unavailable") => {
            let p = &r["problem"];
            let remedy = match p["refreshedBy"].as_str().filter(|s| !s.is_empty()) {
                Some(cmd) => format!("Run {cmd} to refresh login."),
                None => "Sign in again.".into(),
            };
            match p["kind"].as_str() {
                Some("no_quota") => value(&p["detail"]),
                Some("expired") => format!("Login expired at {}. {remedy}", value(&p["expiresAt"])),
                _ => format!("Login rejected (HTTP {}). {remedy}", value(&p["status"])),
            }
        }
        _ => "-".into(),
    }
}
fn retry(r: &Value, key: &str) -> String {
    let mut text = value(&r[key]);
    if let Some(at) = r["retryAt"].as_str().filter(|s| !s.is_empty()) {
        text.push_str(&format!(" Retrying at {at}."));
    }
    text
}
fn window(w: &Value) -> String {
    format!(
        "{}: {} used, {} remaining",
        value(&w["label"]),
        percent(&w["usedPct"]),
        percent(&w["remainingPct"])
    )
}
fn balance(b: &Value) -> String {
    format!(
        "{}: {} used, {} remaining, {} limit ({})",
        value(&b["label"]),
        value(&b["used"]),
        value(&b["remaining"]),
        value(&b["limit"]),
        value(&b["unit"])
    )
}
fn login_errors(e: &Value) -> impl Iterator<Item = String> + '_ {
    items(&e["loginErrors"])
        .iter()
        .map(|l| format!("{}: {}", value(&l["harness"]), failure(&l["report"])))
}
fn successful(e: &Value) -> (&Value, String) {
    let (report, time) = if e["report"]["status"] == "available" {
        (
            &e["report"],
            e["successfulAt"]
                .as_str()
                .or_else(|| e["fetchedAt"].as_str()),
        )
    } else {
        let last = &e["lastSuccessful"];
        (&last["report"], last["fetchedAt"].as_str())
    };
    (
        report,
        time.map_or_else(
            || "No successful update".into(),
            |t| format!("Last successful: {t}"),
        ),
    )
}
fn summary(e: &Value) -> Vec<String> {
    let (report, time) = successful(e);
    let mut lines = items(&report["windows"])
        .iter()
        .map(window)
        .chain(items(&report["balances"]).iter().map(balance))
        .collect::<Vec<_>>();
    if lines.is_empty() {
        lines.push("-".into())
    }
    if e["report"]["status"] == "available" {
        lines.push(time);
        return lines;
    }
    let mut errors = vec![failure(&e["report"])];
    errors.extend(login_errors(e));
    errors.push(time);
    if !report.is_null() {
        errors.extend(lines.into_iter().map(|s| format!("Retained: {s}")))
    }
    errors
}
fn list(entries: &[Value]) {
    if entries.is_empty() {
        println!("No usage reports returned");
        return;
    }
    let mut rows = Vec::new();
    for e in entries {
        for (i, line) in summary(e).into_iter().enumerate() {
            let cell = |v: &Value| if i == 0 { value(v) } else { String::new() };
            rows.push(vec![
                cell(&e["id"]),
                cell(&e["sourceLabel"]),
                cell(&e["account"]["label"]),
                cell(&e["report"]["status"]),
                line,
                cell(&e["fetchedAt"]),
            ]);
        }
    }
    print_table(
        &[
            ("REPORT ID", 0),
            ("SOURCE", 0),
            ("ACCOUNT", 0),
            ("STATUS", 0),
            ("USAGE", 0),
            ("FETCHED (LATEST ATTEMPT)", 0),
        ],
        &rows,
    )
}
fn inspect(e: &Value) -> String {
    let (report, time) = successful(e);
    let mut lines = vec![
        format!("Report ID: {}", value(&e["id"])),
        format!("Source: {}", value(&e["sourceLabel"])),
        format!("Source ID: {}", value(&e["sourceId"])),
        format!("Account: {}", value(&e["account"]["label"])),
        format!("Status: {}", value(&e["report"]["status"])),
        format!("Latest attempt: {}", value(&e["fetchedAt"])),
        time,
    ];
    if e["report"]["status"] != "available" {
        lines.push(format!("Reason: {}", failure(&e["report"])));
        if !report.is_null() {
            lines.push("Retained usage:".into())
        }
    } else if !e["refreshDeferred"].is_null() {
        lines.push(format!(
            "Refresh deferred: {}",
            retry(&e["refreshDeferred"], "reason")
        ));
    }
    if !report.is_null() {
        lines.push(format!("Plan: {}", value(&report["planLabel"])));
        for (key, title) in [
            ("windows", "Windows:"),
            ("balances", "Balances:"),
            ("details", "Details:"),
        ] {
            lines.push(title.into());
            let rows = items(&report[key]);
            if rows.is_empty() {
                lines.push("  -".into())
            }
            for row in rows {
                if key == "details" {
                    lines.push(format!(
                        "  {}: {}",
                        value(&row["label"]),
                        value(&row["value"])
                    ));
                    continue;
                }
                let text = if key == "windows" {
                    window(row)
                } else {
                    balance(row)
                };
                lines.push(format!("  {text} [{}]", value(&row["id"])));
                lines.push(format!("    Resets: {}", value(&row["resetsAt"])));
                if !row["runsOutAt"].is_null() {
                    lines.push(format!("    Runs out: {}", value(&row["runsOutAt"])))
                }
                if !row["shortfallPct"].is_null() {
                    lines.push(format!("    Shortfall: {}", percent(&row["shortfallPct"])))
                }
            }
        }
    }
    if !items(&e["loginErrors"]).is_empty() {
        lines.push("Login failures:".into());
        lines.extend(login_errors(e).map(|s| format!("  {s}")));
    }
    lines.join("\n")
}
