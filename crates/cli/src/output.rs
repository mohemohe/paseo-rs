use std::fmt;
use std::io::IsTerminal;
use std::sync::OnceLock;

use serde_json::{Value, json};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CliError {
    pub code: String,
    pub message: String,
    pub details: Option<String>,
    /// Extra fields merged into the structured `error` object, matching upstream
    /// errors that carry own fields (for example `version` on
    /// `TERMINALS_KEEP_UNSUPPORTED`).
    pub extra: Option<Box<serde_json::Map<String, Value>>>,
}

impl CliError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: None,
            extra: None,
        }
    }

    pub fn with_details(mut self, details: impl Into<String>) -> Self {
        self.details = Some(details.into());
        self
    }

    pub fn with_json_field(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extra
            .get_or_insert_with(|| Box::new(serde_json::Map::new()))
            .insert(key.into(), value);
        self
    }

    pub fn unknown(message: impl Into<String>) -> Self {
        Self::new("UNKNOWN_ERROR", message)
    }

    /// Names the action that failed, unless the error has a code of its own.
    pub fn in_action(self, code: &str, action: &str) -> Self {
        if matches!(self.code.as_str(), "UNKNOWN_ERROR" | "RPC_ERROR") {
            Self::new(code, format!("Failed to {action}: {}", self.message))
        } else {
            self
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

impl From<paseo_client::TargetError> for CliError {
    fn from(error: paseo_client::TargetError) -> Self {
        Self::new(error.code, error.message)
    }
}

/// Upstream `describeConnectionRemedy`.
fn rejected(reason: &str, message: String) -> CliError {
    let (code, remedy) = match reason {
        "auth_required" | "invalid_credential" => (
            "PAIRING_REQUIRED",
            "This daemon only admits paired devices. Ask its owner to run paseo-rs access invite, \
             then connect once with the full link it prints: paseo-rs --host '<link>' ls.",
        ),
        "invalid_invite" | "invite_expired" => (
            "INVITE_REJECTED",
            "The invite was already used, has expired, or was revoked. Ask the owner for a new one.",
        ),
        "account_revoked" => (
            "ACCOUNT_REVOKED",
            "This account was revoked by the daemon's owner. Ask for a new invite.",
        ),
        _ => return CliError::new("DAEMON_UNREACHABLE", message),
    };
    CliError::new(code, message).with_details(remedy)
}

impl From<paseo_client::ClientError> for CliError {
    fn from(error: paseo_client::ClientError) -> Self {
        match error {
            paseo_client::ClientError::PasswordRequired => {
                Self::new("PASSWORD_REQUIRED", error.to_string())
            }
            paseo_client::ClientError::IncorrectPassword => {
                Self::new("INCORRECT_PASSWORD", error.to_string())
            }
            paseo_client::ClientError::Rejected {
                reason, message, ..
            } => rejected(&reason, message),
            paseo_client::ClientError::Rpc { code, message, .. } => {
                Self::new(code.unwrap_or_else(|| "RPC_ERROR".to_owned()), message)
            }
            paseo_client::ClientError::Timeout { message } => {
                Self::new("DAEMON_REQUEST_TIMEOUT", message)
            }
            paseo_client::ClientError::Connect { message }
            | paseo_client::ClientError::Closed { message } => {
                Self::new("DAEMON_UNREACHABLE", message)
            }
            paseo_client::ClientError::Protocol { message }
            | paseo_client::ClientError::InvalidResponse { message, .. } => {
                Self::new("DAEMON_PROTOCOL_ERROR", message)
            }
        }
    }
}

#[derive(Clone, Copy)]
pub enum TableStyle {
    Plain,
    AgentList,
    ProviderList,
    Permission,
    AgentInspect,
}

impl TableStyle {
    fn color(self, header: &str, row: &[String], cell: &str) -> Option<u8> {
        match (self, header, cell) {
            (Self::ProviderList, "STATUS", "available")
            | (Self::Permission, "RESULT", "allowed") => Some(32),
            (Self::ProviderList, "STATUS", "unavailable")
            | (Self::Permission, "RESULT", "denied") => Some(31),
            (Self::AgentList, "STATUS", _) => agent_color(cell),
            (Self::AgentInspect, "VALUE", _) if row[0] == "Status" => agent_color(cell),
            _ => None,
        }
    }
}

fn agent_color(status: &str) -> Option<u8> {
    match status {
        "running" => Some(32),
        "idle" => Some(33),
        "error" => Some(31),
        _ => None,
    }
}

#[cfg(test)]
fn render_table(headers: &[(&str, usize)], rows: &[Vec<String>], no_headers: bool) -> String {
    render_styled_table(headers, rows, no_headers, false, TableStyle::Plain)
}

/// Render an upstream-style fixed-column table: column widths are the maximum
/// of the header, the width hint, and every cell, joined by two spaces.
fn render_styled_table(
    headers: &[(&str, usize)],
    rows: &[Vec<String>],
    no_headers: bool,
    color: bool,
    style: TableStyle,
) -> String {
    let mut output = String::new();
    if rows.is_empty() {
        return output;
    }
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|(header, hint)| {
            if no_headers {
                *hint
            } else {
                header.chars().count().max(*hint)
            }
        })
        .collect();
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            if let Some(width) = widths.get_mut(index) {
                *width = (*width).max(cell.chars().count());
            }
        }
    }
    if !no_headers {
        let header_line = headers
            .iter()
            .enumerate()
            .map(|(index, (header, _))| pad_cell(header, widths[index]))
            .collect::<Vec<_>>()
            .join("  ");
        if color {
            output.push_str(&format!("\x1b[1m{header_line}\x1b[22m"));
        } else {
            output.push_str(&header_line);
        }
        output.push('\n');
    }
    for row in rows {
        let line = row
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                let padded = pad_cell(cell, widths.get(index).copied().unwrap_or(0));
                if color
                    && let Some((header, _)) = headers.get(index)
                    && let Some(code) = style.color(header, row, cell)
                {
                    return format!("\x1b[{code}m{cell}\x1b[39m{}", &padded[cell.len()..]);
                }
                padded
            })
            .collect::<Vec<_>>()
            .join("  ");
        output.push_str(&line);
        output.push('\n');
    }
    output
}

fn pad_cell(cell: &str, width: usize) -> String {
    let visible = cell.chars().count();
    if visible >= width {
        return cell.to_owned();
    }
    format!("{cell}{}", " ".repeat(width - visible))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OutputFormat {
    #[default]
    Table,
    Json,
    Yaml,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OutputOptions {
    pub format: OutputFormat,
    pub quiet: bool,
    pub no_headers: bool,
    pub no_color: bool,
}

fn color_enabled(force_color: Option<&str>, is_terminal: bool, no_color: bool) -> bool {
    match force_color {
        Some("0" | "false") => false,
        Some(_) => true,
        None => is_terminal && !no_color,
    }
}

impl OutputOptions {
    fn color(self) -> bool {
        !self.no_color
            && !self.quiet
            && !self.structured()
            && color_enabled(
                std::env::var("FORCE_COLOR").ok().as_deref(),
                std::io::stdout().is_terminal(),
                std::env::var_os("NO_COLOR").is_some(),
            )
    }

    pub fn structured(&self) -> bool {
        matches!(self.format, OutputFormat::Json | OutputFormat::Yaml)
    }
}

pub fn parse_output_format(raw: &str) -> Result<OutputFormat, CliError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "table" | "cli" => Ok(OutputFormat::Table),
        "json" => Ok(OutputFormat::Json),
        "yaml" => Ok(OutputFormat::Yaml),
        _ => Err(CliError::new(
            "INVALID_FORMAT",
            format!("Unsupported output format: {raw}"),
        )
        .with_details("Supported formats: table, json, yaml")),
    }
}

static OPTIONS: OnceLock<OutputOptions> = OnceLock::new();

pub fn set_output_options(options: OutputOptions) {
    let _ = OPTIONS.set(options);
}

pub fn output_options() -> OutputOptions {
    OPTIONS.get().copied().unwrap_or_default()
}

pub fn render_structured(value: &Value, format: OutputFormat) -> Result<String, CliError> {
    match format {
        OutputFormat::Yaml => yaml_serde::to_string(value)
            .map_err(|error| CliError::unknown(format!("failed to render YAML output: {error}"))),
        _ => serde_json::to_string_pretty(value)
            .map_err(|error| CliError::unknown(format!("failed to render JSON output: {error}"))),
    }
}

pub fn print_json(value: &Value) -> Result<(), CliError> {
    let format = output_options().format;
    let rendered = render_structured(value, format)?;
    if format == OutputFormat::Yaml {
        print!("{rendered}");
    } else {
        println!("{rendered}");
    }
    Ok(())
}

pub enum QuietId<'a> {
    Field(&'a str),
    Fields(&'a str),
    Values(Vec<String>),
}

impl QuietId<'_> {
    fn extract(self, value: &Value) -> Vec<String> {
        let rows = match value {
            Value::Array(rows) => rows.as_slice(),
            row => std::slice::from_ref(row),
        };
        match self {
            Self::Values(ids) => ids,
            Self::Field(key) => rows
                .iter()
                .filter_map(|row| row[key].as_str())
                .map(str::to_owned)
                .collect(),
            Self::Fields(key) => rows
                .iter()
                .filter_map(|row| row[key].as_array())
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        }
    }
}

pub fn print_output(
    value: &Value,
    quiet: QuietId<'_>,
    human: impl FnOnce(),
) -> Result<(), CliError> {
    let options = output_options();
    if options.quiet {
        for id in quiet.extract(value) {
            println!("{id}");
        }
    } else if options.structured() {
        return print_json(value);
    } else {
        human();
    }
    Ok(())
}

pub fn print_table(headers: &[(&str, usize)], rows: &[Vec<String>]) {
    let style = if matches!(headers, [("KEY", _), ("VALUE", _)]) {
        TableStyle::AgentInspect
    } else {
        TableStyle::Plain
    };
    print_styled_table(headers, rows, style);
}

pub fn print_styled_table(headers: &[(&str, usize)], rows: &[Vec<String>], style: TableStyle) {
    let options = output_options();
    print!(
        "{}",
        render_styled_table(headers, rows, options.no_headers, options.color(), style)
    );
}

fn error_value(error: &CliError) -> Value {
    let mut value = json!({"error": {"code": error.code, "message": error.message}});
    if let Some(details) = &error.details {
        value["error"]["details"] = json!(details);
    }
    if let Some(extra) = &error.extra
        && let Some(object) = value["error"].as_object_mut()
    {
        object.extend(
            extra
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
    value
}

pub fn print_error(error: &CliError, format: OutputFormat) {
    if format != OutputFormat::Table {
        let value = error_value(error);
        if let Ok(rendered) = render_structured(&value, format) {
            eprintln!("{}", rendered.trim_end_matches('\n'));
            return;
        }
    }
    if format == OutputFormat::Table && output_options().color() {
        eprintln!("\x1b[31mError: \x1b[39m{}", error.message);
    } else {
        eprintln!("Error: {}", error.message);
    }
    if let Some(details) = error.details.as_deref().filter(|s| !s.is_empty()) {
        eprintln!("{details}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn force_color_zero_or_false_disables_terminal_color() {
        assert!(color_enabled(None, true, false));
        for value in ["0", "false"] {
            assert!(!color_enabled(Some(value), true, false));
        }
        assert!(color_enabled(Some("1"), false, false));
    }

    #[test]
    fn status_colors_preserve_padding() {
        for (style, header, value, code) in [
            (TableStyle::AgentList, "STATUS", "running", 32),
            (TableStyle::AgentList, "STATUS", "idle", 33),
            (TableStyle::AgentInspect, "VALUE", "error", 31),
            (TableStyle::ProviderList, "STATUS", "available", 32),
            (TableStyle::ProviderList, "STATUS", "unavailable", 31),
            (TableStyle::Permission, "RESULT", "allowed", 32),
            (TableStyle::Permission, "RESULT", "denied", 31),
        ] {
            let headers = [("KEY", 0), (header, 12)];
            let rows = [vec!["Status".into(), value.into()]];
            let colored = render_styled_table(&headers, &rows, true, true, style);
            let styled = format!("\x1b[{code}m{value}\x1b[39m");
            assert!(colored.contains(&styled));
            assert_eq!(
                colored.replace(&styled, value),
                render_table(&headers, &rows, true)
            );
        }
    }

    #[test]
    fn formats() {
        for (raw, expected) in [
            ("table", OutputFormat::Table),
            ("cli", OutputFormat::Table),
            ("json", OutputFormat::Json),
            ("yaml", OutputFormat::Yaml),
            (" YAML ", OutputFormat::Yaml),
        ] {
            assert_eq!(parse_output_format(raw), Ok(expected));
        }
        assert_eq!(
            parse_output_format("bogus"),
            Err(
                CliError::new("INVALID_FORMAT", "Unsupported output format: bogus")
                    .with_details("Supported formats: table, json, yaml")
            )
        );
    }

    #[test]
    fn yaml_documents() {
        for (value, expected) in [
            (json!({"id":"abc"}), "id: abc\n"),
            (json!([{"id":"abc"},{"id":"def"}]), "- id: abc\n- id: def\n"),
            (json!([]), "[]\n"),
        ] {
            assert_eq!(
                render_structured(&value, OutputFormat::Yaml),
                Ok(expected.to_owned())
            );
        }
    }

    #[test]
    fn table_widths() {
        let headers = [("TITLE", 3), ("ID", 3)];
        let rows = [vec!["猫".into(), "x".into()]];
        assert_eq!(
            render_table(&headers, &rows, false),
            "TITLE  ID \n猫      x  \n"
        );
        assert_eq!(render_table(&headers, &rows, true), "猫    x  \n");
        assert_eq!(render_table(&headers, &[], false), "");
        let long = [
            vec!["long title".into(), "x".into()],
            vec!["a".into(), "y".into()],
        ];
        assert_eq!(
            render_table(&headers, &long, true),
            "long title  x  \na           y  \n"
        );
    }

    #[test]
    fn table_preserves_empty_title() {
        let headers = [("ID", 2), ("TITLE", 5)];
        let rows = [vec!["42".into(), String::new()]];
        assert_eq!(
            render_table(&headers, &rows, false),
            "ID  TITLE\n42       \n"
        );
    }

    #[test]
    fn error_json_includes_extra_fields_only_when_set() {
        let plain = CliError::new("SOME_ERROR", "plain message");
        assert_eq!(
            error_value(&plain),
            json!({"error": {"code": "SOME_ERROR", "message": "plain message"}})
        );
        let with_version = CliError::new("TERMINALS_KEEP_UNSUPPORTED", "unsupported")
            .with_details("details")
            .with_json_field("version", json!("0.11.0"));
        assert_eq!(
            error_value(&with_version),
            json!({
                "error": {
                    "code": "TERMINALS_KEEP_UNSUPPORTED",
                    "message": "unsupported",
                    "details": "details",
                    "version": "0.11.0"
                }
            })
        );
        let null_version = CliError::new("TERMINALS_KEEP_UNSUPPORTED", "unsupported")
            .with_json_field("version", json!(Option::<String>::None));
        assert_eq!(error_value(&null_version)["error"]["version"], Value::Null);
    }

    #[test]
    fn quiet_ids() {
        assert_eq!(QuietId::Field("id").extract(&json!({"id":"a"})), ["a"]);
        assert_eq!(
            QuietId::Field("id").extract(&json!([{"id":"a"},{"id":"b"}])),
            ["a", "b"]
        );
        assert!(QuietId::Field("id").extract(&json!([])).is_empty());
        assert_eq!(
            QuietId::Fields("ids").extract(&json!({"ids":["a","b"]})),
            ["a", "b"]
        );
    }
}
