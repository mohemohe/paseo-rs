use std::fmt;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CliError {
    pub code: String,
    pub message: String,
    details: Option<String>,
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

pub fn print_json(value: &serde_json::Value) -> Result<(), CliError> {
    let rendered = serde_json::to_string_pretty(value)
        .map_err(|error| CliError::unknown(format!("failed to render JSON output: {error}")))?;
    println!("{rendered}");
    Ok(())
}

pub fn print_error(error: &CliError, json: bool) {
    if json {
        let mut rendered = serde_json::json!({
            "error": {
                "code": error.code.as_str(),
                "message": error.message.as_str(),
            }
        });
        if let Some(details) = &error.details {
            rendered["error"]["details"] = details.as_str().into();
        }
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&rendered).unwrap_or_else(|_| {
                "{\"error\":{\"code\":\"UNKNOWN_ERROR\",\"message\":\"failed to render error\"}}"
                    .to_owned()
            })
        );
    } else {
        eprintln!("Error [{}]: {}", error.code, error.message);
        if let Some(details) = &error.details {
            eprintln!("{details}");
        }
    }
}
