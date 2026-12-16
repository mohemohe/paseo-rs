use crate::output::{print_output, print_table, CliError, QuietId};
use paseo_protocol::{
    ScheduleCadence, ScheduleRun, ScheduleSummary, ScheduleTarget, StoredSchedule,
};
use serde_json::{json, Value};

const SUMMARY: &[(&str, usize, &str)] = &[
    ("ID", 10, "id"),
    ("NAME", 20, "name"),
    ("CADENCE", 20, "cadence"),
    ("TARGET", 20, "target"),
    ("STATUS", 12, "status"),
    ("NEXT RUN", 24, "nextRunAt"),
];

fn table(value: Value, columns: &[(&str, usize, &str)], hidden: usize) -> Result<(), CliError> {
    print_output(&value, QuietId::Field("id"), || {
        if hidden > 0 {
            eprintln!(
                "Schedules targeting existing agents: {hidden} hidden. Use --all to include them."
            )
        }
        let values = value
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(&value));
        let headers = columns
            .iter()
            .map(|&(label, width, _)| (label, width))
            .collect::<Vec<_>>();
        let rows = values
            .iter()
            .map(|row| {
                columns
                    .iter()
                    .map(|&(_, _, key)| row[key].as_str().unwrap_or_default().to_owned())
                    .collect()
            })
            .collect::<Vec<_>>();
        print_table(&headers, &rows);
    })
}
fn short(id: &str) -> String {
    id.chars().take(7).collect()
}
fn target(t: &ScheduleTarget) -> String {
    match t {
        ScheduleTarget::Agent { agent_id } => format!("agent:{}", short(agent_id)),
        ScheduleTarget::NewAgent { config } => {
            let mut out = format!("new-agent:{}", config.provider);
            if let Some(model) = config.model.as_ref().filter(|s| !s.is_empty()) {
                out.push('/');
                out.push_str(model)
            }
            out
        }
    }
}
fn cadence(c: &ScheduleCadence, inspect: bool) -> String {
    match c {
        ScheduleCadence::Cron {
            expression,
            timezone,
        } => match timezone.as_deref() {
            None | Some("") => format!("cron:{expression}"),
            Some(zone) => format!("cron:{expression} ({zone})"),
        },
        ScheduleCadence::Every { every_ms } if inspect => format!("every:{every_ms}ms"),
        ScheduleCadence::Every { every_ms } => {
            let seconds = every_ms / 1000;
            let mut result = String::from("every:");
            for (n, unit) in [
                (seconds / 3600, "h"),
                (seconds / 60 % 60, "m"),
                (seconds % 60, "s"),
            ] {
                if n > 0 || (seconds == 0 && unit == "s") {
                    result.push_str(&format!("{n}{unit}"))
                }
            }
            result
        }
    }
}
fn summary(s: ScheduleSummary) -> Value {
    json!({"id":s.id,"name":s.name,"cadence":cadence(&s.cadence,false),"target":target(&s.target),"status":s.status,"nextRunAt":s.next_run_at,"lastRunAt":s.last_run_at})
}
pub(super) fn single(s: ScheduleSummary) -> Result<(), CliError> {
    table(summary(s), SUMMARY, 0)
}
pub(super) fn list(schedules: Vec<ScheduleSummary>, all: bool) -> Result<(), CliError> {
    let total = schedules.len();
    let rows = schedules
        .into_iter()
        .filter(|s| all || matches!(s.target, ScheduleTarget::NewAgent { .. }))
        .map(summary)
        .collect::<Vec<_>>();
    let hidden = total - rows.len();
    table(Value::Array(rows), SUMMARY, hidden)
}
pub(super) fn deleted(id: String) -> Result<(), CliError> {
    table(
        json!({"id":id,"status":"deleted"}),
        &[("ID", 10, "id"), ("STATUS", 12, "status")],
        0,
    )
}
pub(super) fn logs(runs: Vec<ScheduleRun>) -> Result<(), CliError> {
    let rows=runs.into_iter().map(|r|json!({"id":r.id,"status":r.status,"startedAt":r.started_at,"agentId":r.agent_id.0.as_deref().filter(|s|!s.is_empty()).map(short),"output":r.output,"error":r.error})).collect();
    table(
        Value::Array(rows),
        &[
            ("RUN ID", 14, "id"),
            ("STATUS", 12, "status"),
            ("STARTED", 24, "startedAt"),
            ("AGENT", 12, "agentId"),
            ("OUTPUT", 40, "output"),
            ("ERROR", 40, "error"),
        ],
        0,
    )
}
pub(super) fn inspect(s: StoredSchedule) -> Result<(), CliError> {
    let record = json!(s);
    let mut rows = Vec::new();
    let mut add = |key: &str, v: Value| {
        rows.push(vec![
            key.to_owned(),
            match v {
                Value::String(text) => text,
                _ => v.to_string(),
            },
        ])
    };
    add("Id", json!(s.id));
    add("Name", json!(s.name));
    add("Prompt", json!(s.prompt));
    add("Cadence", json!(cadence(&s.cadence, true)));
    add("Target", json!(target(&s.target)));
    if let ScheduleTarget::NewAgent { config } = &s.target {
        add(
            "ArchiveOnFinish",
            json!(config.archive_on_finish.unwrap_or(true)),
        )
    }
    add("Status", json!(s.status));
    add("CreatedAt", json!(s.created_at));
    add("UpdatedAt", json!(s.updated_at));
    add("NextRunAt", json!(s.next_run_at));
    add("LastRunAt", json!(s.last_run_at));
    add("PausedAt", json!(s.paused_at));
    add("ExpiresAt", json!(s.expires_at));
    add("MaxRuns", json!(s.max_runs));
    add("RunCount", json!(s.runs.len()));
    let keys = rows.iter().map(|row| row[0].clone()).collect();
    print_output(&record, QuietId::Values(keys), || {
        print_table(&[("KEY", 18), ("VALUE", 80)], &rows)
    })
}
