use std::fmt;
use std::sync::OnceLock;

use serde_json::{Value, json};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CliError {
    pub code: String,
    pub message: String,
    pub details: Option<String>,
}

impl CliError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: impl Into<String>) -> Self {
        self.details = Some(details.into());
        self
    }

    pub fn unknown(message: impl Into<String>) -> Self {
        Self::new("UNKNOWN_ERROR", message)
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

impl From<paseo_client::ClientError> for CliError {
    fn from(error: paseo_client::ClientError) -> Self {
        match error {
            paseo_client::ClientError::PasswordRequired => {
                Self::new("PASSWORD_REQUIRED", error.to_string())
            }
            paseo_client::ClientError::IncorrectPassword => {
                Self::new("INCORRECT_PASSWORD", error.to_string())
            }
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

/// Render an upstream-style fixed-column table: column widths are the maximum
/// of the header, the width hint, and every cell, joined by two spaces.
pub fn render_table(headers: &[(&str, usize)], rows: &[Vec<String>], no_headers: bool) -> String {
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
        output.push_str(&header_line);
        output.push('\n');
    }
    for row in rows {
        let line = row
            .iter()
            .enumerate()
            .map(|(index, cell)| pad_cell(cell, widths.get(index).copied().unwrap_or(0)))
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
}

impl OutputOptions {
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
    print!(
        "{}",
        render_table(headers, rows, output_options().no_headers)
    );
}

pub fn print_error(error: &CliError, format: OutputFormat) {
    if format != OutputFormat::Table {
        let mut value = json!({"error": {"code": error.code, "message": error.message}});
        if let Some(details) = &error.details {
            value["error"]["details"] = json!(details);
        }
        if let Ok(rendered) = render_structured(&value, format) {
            eprintln!("{}", rendered.trim_end_matches('\n'));
            return;
        }
    }
    eprintln!("Error [{}]: {}", error.code, error.message);
    if let Some(details) = &error.details {
        eprintln!("{details}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
