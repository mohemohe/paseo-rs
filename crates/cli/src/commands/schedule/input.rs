use super::super::agent_support::{duration_ms_allow_zero, resolve_provider_model};
use crate::output::CliError;
use clap::ArgMatches;
use paseo_client::{ScheduleCreateOptions, SchedulePatch};
use paseo_protocol::{
    OptionalNullable as Field, ScheduleCadence, ScheduleCreateTarget, ScheduleNewAgentConfig,
    ScheduleNewAgentConfigPatch,
};
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) fn value<'a>(m: &'a ArgMatches, key: &str) -> Option<&'a str> {
    m.get_one::<String>(key).map(String::as_str)
}
pub(super) fn trimmed<'a>(m: &'a ArgMatches, key: &str) -> Option<&'a str> {
    value(m, key).map(str::trim)
}
fn nullable(s: Option<&str>) -> Field<String> {
    match s {
        None => Field::Missing,
        Some("") => Field::Null,
        Some(v) => Field::Value(v.into()),
    }
}
fn archive(m: &ArgMatches) -> Option<bool> {
    if m.get_flag("archive-on-finish") {
        Some(true)
    } else if m.get_flag("no-archive-on-finish") {
        Some(false)
    } else {
        None
    }
}

fn every(raw: &str) -> Result<String, CliError> {
    let ms = duration_ms_allow_zero(raw).map_err(CliError::unknown)?;
    let minutes = ms / 60000;
    if ms % 60000 == 0 {
        match minutes {
            1..=59 if 60 % minutes == 0 => return Ok(format!("*/{minutes} * * * *")),
            60 => return Ok("0 * * * *".into()),
            120..=1439 if minutes % 60 == 0 && 1440 % minutes == 0 => {
                return Ok(format!("0 */{} * * *", minutes / 60));
            }
            1440 => return Ok("0 0 * * *".into()),
            _ => {}
        }
    }
    Err(CliError::new(
        "UNREPRESENTABLE_CADENCE",
        format!("{raw} cannot be represented faithfully by five-field cron"),
    )
    .with_details("Use --cron for calendar schedules"))
}

fn cadence(m: &ArgMatches) -> Result<Option<ScheduleCadence>, CliError> {
    let preset = value(m, "every");
    let cron = trimmed(m, "cron");
    if preset.is_some() && cron.is_some() {
        return Err(CliError::new(
            "INVALID_CADENCE",
            "Specify at most one of --every or --cron",
        ));
    }
    let timezone = trimmed(m, "timezone");
    if timezone == Some("") {
        return Err(CliError::new(
            "INVALID_TIME_ZONE",
            "--timezone cannot be empty",
        ));
    }
    if timezone.is_some() && cron.is_none() {
        return Err(CliError::new(
            "INVALID_TIME_ZONE",
            "--timezone can only be used with --cron",
        ));
    }
    let expression = preset
        .map(every)
        .transpose()?
        .or_else(|| cron.map(str::to_owned));
    Ok(expression.map(|expression| ScheduleCadence::Cron {
        expression,
        timezone: timezone.map(str::to_owned),
    }))
}

fn positive(raw: &str) -> Result<u64, CliError> {
    // Number.parseInt(value, 10) accepts a leading decimal integer.
    let digits = raw
        .trim_start()
        .strip_prefix('+')
        .unwrap_or(raw.trim_start());
    let end = digits.bytes().take_while(u8::is_ascii_digit).count();
    digits[..end]
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| CliError::new("INVALID_INTEGER", "--max-runs must be a positive integer"))
}

pub(super) fn expiration(raw: &str) -> Result<String, CliError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| CliError::unknown(e.to_string()))?;
    let ms = now.as_millis() + u128::from(duration_ms_allow_zero(raw).map_err(CliError::unknown)?);
    if ms > 8_640_000_000_000_000 {
        return Err(CliError::unknown("Invalid time value"));
    }
    Ok(iso_utc(ms as u64))
}

// UTC Gregorian date from Unix days, using March-based 400-year eras (civil_from_days).
fn iso_utc(ms: u64) -> String {
    let days = ms / 86_400_000 + 719468;
    let era = days / 146097;
    let d = days % 146097;
    let y = (d - d / 1460 + d / 36524 - d / 146096) / 365;
    let doy = d - (365 * y + y / 4 - y / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = (mp + 2) % 12 + 1;
    let year = y + era * 400 + u64::from(month <= 2);
    let year = if year > 9999 {
        format!("+{year:06}")
    } else {
        year.to_string()
    };
    format!(
        "{year}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        ms / 3600000 % 24,
        ms / 60000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

fn provider_model(
    provider: Option<&str>,
    model: Option<&str>,
) -> Result<(Option<String>, Option<String>), CliError> {
    if provider == Some("") {
        return Err(CliError::new("MISSING_PROVIDER","Provider is required").with_details("Pass --provider <provider> or --provider <provider>/<model>. Use `paseo provider ls` to see providers and `paseo provider models <provider>` to see models."));
    }
    resolve_provider_model(provider, model)
}

pub(super) struct Create {
    pub prompt: String,
    pub cadence: ScheduleCadence,
    pub target: ScheduleCreateTarget,
    pub options: ScheduleCreateOptions,
}

pub(super) fn create(m: &ArgMatches, remote: bool) -> Result<Create, CliError> {
    let prompt = trimmed(m, "prompt").unwrap_or_default();
    if prompt.is_empty() {
        return Err(CliError::new(
            "INVALID_PROMPT",
            "Schedule prompt cannot be empty",
        ));
    }
    let cadence = cadence(m)?.ok_or_else(|| {
        CliError::new(
            "INVALID_CADENCE",
            "Specify exactly one of --every or --cron",
        )
    })?;
    let cwd = trimmed(m, "cwd");
    if remote && cwd.unwrap_or_default().is_empty() {
        return Err(CliError::new(
            "MISSING_CWD",
            "--cwd is required when --host is specified (the local working directory will not exist on the remote daemon)",
        ));
    }
    let thinking = trimmed(m, "thinking");
    if thinking == Some("") {
        return Err(CliError::new(
            "INVALID_THINKING_OPTION",
            "--thinking cannot be empty",
        ));
    }
    let mode = trimmed(m, "mode");
    let provider = trimmed(m, "provider");
    let archive_on_finish = archive(m);
    let target=match trimmed(m,"target").unwrap_or_default(){
 ""|"new-agent"=>{
 let (provider,model)=provider_model(Some(provider.unwrap_or_default()),None)?;
 let cwd=match cwd{Some(path)=>path.into(),None=>std::env::current_dir().map_err(|e|CliError::unknown(e.to_string()))?.display().to_string()};
 ScheduleCreateTarget::NewAgent{config:Box::new(ScheduleNewAgentConfig{
 provider:provider.unwrap_or_default(),cwd,model,mode_id:mode.filter(|v|!v.is_empty()).map(str::to_owned),thinking_option_id:thinking.map(str::to_owned),archive_on_finish,
 isolation:None,title:Field::Missing,provider_options:None,feature_values:None,system_prompt:None,mcp_servers:None,extra:Default::default()
 })}
 }
 _ if provider.is_some()||mode.is_some()||thinking.is_some()||archive_on_finish.is_some()=>return Err(CliError::new("INVALID_TARGET","--provider/--mode/--thinking/--archive-on-finish can only be used with a new-agent target").with_details("Use --target new-agent or omit --target to create a new agent schedule")),
 "self"=>{
 let agent_id=std::env::var("PASEO_AGENT_ID").unwrap_or_default().trim().to_owned();
 if agent_id.is_empty(){return Err(CliError::new("INVALID_TARGET","--target self requires running inside a Paseo agent"))}
 ScheduleCreateTarget::SelfAgent{agent_id}
 }
 id=>ScheduleCreateTarget::Agent{agent_id:id.into()}
 };
    let options = ScheduleCreateOptions {
        name: trimmed(m, "name")
            .filter(|v| !v.is_empty())
            .map(str::to_owned),
        max_runs: value(m, "max-runs").map(positive).transpose()?,
        expires_at: value(m, "expires-in").map(expiration).transpose()?,
        run_on_create: Some(m.get_flag("run-now")),
    };
    Ok(Create {
        prompt: prompt.into(),
        cadence,
        target,
        options,
    })
}

pub(super) fn update(m: &ArgMatches, id: &str) -> Result<SchedulePatch, CliError> {
    if id.trim().is_empty() {
        return Err(CliError::new(
            "INVALID_SCHEDULE_ID",
            "Schedule id cannot be empty",
        ));
    }
    let cadence = cadence(m)?;
    let (provider, model) = provider_model(trimmed(m, "provider"), trimmed(m, "model"))?;
    let mode = trimmed(m, "mode");
    let cwd = trimmed(m, "cwd");
    if cwd == Some("") {
        return Err(CliError::new("INVALID_CWD", "--cwd cannot be empty"));
    }
    let archive_on_finish = archive(m);
    let new_agent_config = (provider.is_some()
        || model.is_some()
        || mode.is_some()
        || cwd.is_some()
        || archive_on_finish.is_some())
    .then(|| ScheduleNewAgentConfigPatch {
        provider,
        model: nullable(model.as_deref()),
        mode_id: nullable(mode),
        cwd: cwd.map(str::to_owned),
        archive_on_finish,
        thinking_option_id: Field::Missing,
        isolation: None,
    });
    let max_runs = match (value(m, "max-runs"), m.get_flag("no-max-runs")) {
        (Some(_), true) => {
            return Err(CliError::new(
                "CONFLICTING_MAX_RUNS",
                "Use either --max-runs <n> or --no-max-runs, not both",
            ));
        }
        (Some(v), false) => Field::Value(positive(v)?),
        (None, true) => Field::Null,
        _ => Field::Missing,
    };
    let expires_at = match (value(m, "expires-in"), m.get_flag("no-expires-in")) {
        (Some(_), true) => {
            return Err(CliError::new(
                "CONFLICTING_EXPIRES",
                "Use either --expires-in <duration> or --no-expires-in, not both",
            ));
        }
        (Some(v), false) => Field::Value(expiration(v)?),
        (None, true) => Field::Null,
        _ => Field::Missing,
    };
    let name = nullable(trimmed(m, "name"));
    let prompt = trimmed(m, "prompt");
    if prompt == Some("") {
        return Err(CliError::new("INVALID_PROMPT", "--prompt cannot be empty"));
    }
    if name.is_missing()
        && prompt.is_none()
        && cadence.is_none()
        && new_agent_config.is_none()
        && max_runs.is_missing()
        && expires_at.is_missing()
    {
        return Err(CliError::new(
            "NO_UPDATES",
            "Specify at least one field to update",
        ));
    }
    Ok(SchedulePatch {
        name,
        prompt: prompt.map(str::to_owned),
        cadence,
        new_agent_config,
        max_runs,
        expires_at,
    })
}
