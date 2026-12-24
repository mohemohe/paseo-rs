//! Follows one attempt to sign in and answers what it asks (upstream `observeFlow`).
use std::collections::HashSet;
use std::io::{self, BufRead as _};
use std::process::{Command, Stdio};

use paseo_protocol::{
    AuthAction, AuthAttempt, AuthAttemptState, AuthCancelOutcome,
    AuthenticationInputRequestPayload, SessionInboundMessage, SessionOutboundMessage,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{Host, attempt_request, unexpected};
use crate::client::{ClientError, Liveness, new_request_id};
use crate::commands::stop;
use crate::hidden_input::HiddenInput;
use crate::output::CliError;

/// An attempt and how to go on with it.
pub struct Receipt {
    id: String,
    attempt: Option<AuthAttempt>,
    pub outcome: Option<&'static str>,
    error: Option<&'static str>,
}

impl Receipt {
    pub fn of(attempt: AuthAttempt) -> Self {
        Self {
            id: attempt.id.clone(),
            attempt: Some(attempt),
            outcome: None,
            error: None,
        }
    }

    fn next(&self) -> Vec<(&'static str, String)> {
        let id = &self.id;
        let prompt = self.attempt.as_ref().and_then(|own| own.prompt.as_ref());
        let mut next = vec![("observe", format!("paseo-rs auth observe {id} --wait"))];
        next.extend(prompt.map(|prompt| {
            let command = format!("paseo-rs auth input {id} --prompt {} --stdin", prompt.id);
            ("input", command)
        }));
        next.push(("cancel", format!("paseo-rs auth cancel {id}")));
        next
    }

    pub fn json(&self) -> Value {
        let next: serde_json::Map<_, _> = self
            .next()
            .into_iter()
            .map(|(name, command)| (name.to_owned(), Value::from(command)))
            .collect();
        let mut value = json!({"attemptId": self.id, "next": next});
        if let Some(attempt) = &self.attempt {
            value["attempt"] = json!(attempt);
        }
        if let Some(outcome) = self.outcome {
            value["outcome"] = outcome.into();
        }
        if let Some(error) = self.error {
            value["error"] = error.into();
        }
        value
    }

    pub fn describe(&self) -> String {
        let mut lines = vec![match &self.attempt {
            Some(attempt) => describe(attempt),
            None => format!("Attempt {}: outcome unknown", self.id),
        }];
        lines.extend(self.error.map(str::to_owned));
        lines.extend(self.outcome.map(|outcome| {
            let late = if outcome == "too_late" {
                "; finalization was admitted. Its result may still be unknown."
            } else {
                ""
            };
            format!("Cancellation: {outcome}{late}")
        }));
        lines.push("Use the same daemon target and CLI home for follow-up commands:".to_owned());
        lines.extend(self.next().into_iter().map(|(_, command)| command));
        lines.join("\n")
    }
}

fn describe(attempt: &AuthAttempt) -> String {
    let state = json!(attempt.state);
    let mut lines = vec![
        format!(
            "Attempt {}: {}",
            attempt.id,
            state.as_str().unwrap_or_default()
        ),
        format!(
            "Source: {}; method: {}",
            attempt.source_id, attempt.method_id
        ),
        format!("Attempt deadline: {}", attempt.deadline),
    ];
    if let Some(step) = &attempt.step {
        lines.push(step.message.clone());
        lines.extend(
            step.expires_at
                .as_ref()
                .map(|at| format!("Step deadline: {at}")),
        );
        lines.extend(step.actions.iter().map(|action| match action {
            AuthAction::OpenUrl { url, label } => format!("{label}: {url}"),
            AuthAction::ShowCode { code, instruction } => format!("{instruction}: {code}"),
            AuthAction::CopyCommand { command, label } => format!("{label}: {command}"),
        }));
    }
    if let Some(prompt) = &attempt.prompt {
        let secret = if prompt.secret { " (secret)" } else { "" };
        lines.push(format!(
            "Input required: {}{secret}; prompt {}",
            prompt.label, prompt.id
        ));
    }
    lines.extend(attempt.error.clone());
    lines.join("\n")
}

pub async fn cancel(host: &mut Host, id: &str) -> Result<Receipt, ClientError> {
    let message =
        |request_id| SessionInboundMessage::AuthenticationCancel(attempt_request(request_id, id));
    let response = host.request(message).await?;
    let SessionOutboundMessage::AuthenticationCancelResponse { payload } = response else {
        return Err(ClientError::Shared(paseo_client::ClientError::Protocol {
            message: "unexpected response to authentication.cancel.request".to_owned(),
        }));
    };
    Ok(Receipt {
        outcome: Some(match payload.outcome {
            AuthCancelOutcome::Cancelled => "cancelled",
            AuthCancelOutcome::TooLate => "too_late",
            AuthCancelOutcome::Terminal => "terminal",
        }),
        ..Receipt::of(payload.attempt)
    })
}

/// The lines typed on the terminal. A read that started cannot be stopped, so there is only one.
struct Lines {
    wanted: std::sync::mpsc::Sender<()>,
    typed: mpsc::UnboundedReceiver<Option<String>>,
    reading: bool,
}

impl Lines {
    fn new() -> Self {
        let (wanted, wishes) = std::sync::mpsc::channel();
        let (sender, typed) = mpsc::unbounded_channel();
        std::thread::spawn(move || {
            while wishes.recv().is_ok() {
                let mut line = String::new();
                let read = io::stdin().lock().read_line(&mut line);
                let line = read.is_ok_and(|read| read > 0).then(|| {
                    let line = line.strip_suffix('\n').unwrap_or(&line);
                    line.strip_suffix('\r').unwrap_or(line).to_owned()
                });
                if sender.send(line).is_err() {
                    return;
                }
            }
        });
        Self {
            wanted,
            typed,
            reading: false,
        }
    }

    fn want(&mut self) {
        if !self.reading {
            self.reading = self.wanted.send(()).is_ok();
        }
    }

    /// `None` when the input ended.
    async fn next(&mut self) -> Option<String> {
        let line = self.typed.recv().await.flatten();
        self.reading = false;
        line
    }
}

pub(in crate::commands) fn open_browser(url: &str) -> io::Result<()> {
    let mut command = match std::env::consts::OS {
        "windows" => {
            let mut command = Command::new("rundll32.exe");
            command.arg("url.dll,FileProtocolHandler");
            command
        }
        "macos" => Command::new("open"),
        _ => Command::new("xdg-open"),
    };
    let mut child = command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

pub struct Follow {
    pub wait: bool,
    pub human: bool,
    pub interactive: bool,
    pub open_browser: bool,
}

impl Follow {
    /// Returns where the attempt got and the exit code for it.
    pub async fn run(&self, host: &mut Host, id: &str) -> Result<(Receipt, i32), CliError> {
        let message = |request_id| {
            SessionInboundMessage::AuthenticationObserveAttempt(attempt_request(request_id, id))
        };
        let response = host.request(message).await;
        let response = response.map_err(ClientError::into_cli_error)?;
        let SessionOutboundMessage::AuthenticationObserveAttemptResponse { payload } = response
        else {
            return Err(unexpected("authentication.observe_attempt.response"));
        };
        let (mut attempt, subscription) = (payload.attempt, payload.subscription_id);
        let mut shown = None;
        let mut opened = HashSet::new();
        let mut lines: Option<Lines> = None;
        let mut asked: Option<String> = None;
        let mut submitted: Option<String> = None;
        let mut hidden: Option<HiddenInput> = None;
        let mut sending: Option<String> = None;
        let mut liveness = Liveness::new();
        let mut stopped = std::pin::pin!(stop());
        loop {
            let ended = matches!(
                attempt.state,
                AuthAttemptState::Succeeded
                    | AuthAttemptState::Failed
                    | AuthAttemptState::Cancelled
                    | AuthAttemptState::Expired
            );
            if !self.wait || ended {
                let failed = ended && attempt.state != AuthAttemptState::Succeeded;
                return Ok((Receipt::of(attempt), i32::from(failed)));
            }
            let prompt = attempt.prompt.clone();
            if asked != prompt.as_ref().map(|prompt| prompt.id.clone()) {
                hidden = None;
            }
            if self.human && shown.as_ref() != Some(&attempt) {
                eprintln!("{}", describe(&attempt));
                shown = Some(attempt.clone());
            }
            let actions = attempt.step.iter().flat_map(|step| &step.actions);
            for action in actions {
                if let AuthAction::OpenUrl { url, .. } = action
                    && self.open_browser
                    && opened.insert(url.clone())
                    && open_browser(url).is_err()
                {
                    eprintln!("Unable to open browser. Open the printed link on this machine.");
                }
            }
            if let Some(prompt) = &prompt
                && submitted.as_ref() != Some(&prompt.id)
                && asked.as_ref() != Some(&prompt.id)
            {
                if !self.interactive {
                    return Ok((Receipt::of(attempt), 2));
                }
                if prompt.secret {
                    hidden = Some(HiddenInput::start().map_err(|error| {
                        CliError::new("AUTH_INPUT_REQUIRED", error.to_string())
                            .with_json_field("details", Receipt::of(attempt.clone()).json())
                    })?);
                }
                eprint!("{}: ", prompt.label);
                lines.get_or_insert_with(Lines::new).want();
                asked = Some(prompt.id.clone());
            }

            let typed = async {
                match &mut lines {
                    Some(lines) if lines.reading => lines.next().await,
                    _ => std::future::pending().await,
                }
            };
            tokio::select! {
                message = host.client.next_session_message_answering_live(sending.as_deref(), &mut liveness) => {
                    match message {
                        Ok(SessionOutboundMessage::AuthenticationAttemptUpdate { payload })
                            if payload.subscription_id == subscription => attempt = payload.attempt,
                        // The updates tell what the answer led to.
                        Ok(SessionOutboundMessage::AuthenticationInputResponse { .. }) => sending = None,
                        Ok(_) => {}
                        Err(ClientError::Shared(paseo_client::ClientError::Rpc { request_id, message, .. })) => {
                            if sending.as_ref() == Some(&request_id) {
                                return Err(CliError::new("AUTH_INPUT_UNCONFIRMED", message)
                                    .with_json_field("details", Receipt::of(attempt).json()));
                            }
                        }
                        Err(_) => {
                            return Err(CliError::new(
                                "AUTH_HOST_OFFLINE",
                                "Host disconnected. Resume this attempt; do not start another login.",
                            )
                            .with_json_field("details", Receipt::of(attempt).json()));
                        }
                    }
                }
                line = typed => {
                    hidden = None;
                    let Some(value) = line else {
                        return Ok((interrupt(host, attempt).await, 130));
                    };
                    // It was typed for an earlier prompt, unless this one is on the screen.
                    if let Some(prompt) = prompt.filter(|prompt| asked.as_ref() == Some(&prompt.id)) {
                        let request_id = new_request_id();
                        submitted = Some(prompt.id.clone());
                        let input = AuthenticationInputRequestPayload {
                            request_id: request_id.clone(),
                            attempt_id: id.to_owned(),
                            prompt_id: prompt.id,
                            value,
                        };
                        let input = SessionInboundMessage::AuthenticationInput(Box::new(input));
                        host.client.send(input).await.map_err(|error| {
                            CliError::new("AUTH_INPUT_UNCONFIRMED", error.to_string())
                                .with_json_field("details", Receipt::of(attempt.clone()).json())
                        })?;
                        sending = Some(request_id);
                    }
                }
                _ = &mut stopped => {
                    drop(hidden);
                    return Ok((interrupt(host, attempt).await, 130));
                }
            }
        }
    }
}

/// The person gave up, so the host should too.
async fn interrupt(host: &mut Host, attempt: AuthAttempt) -> Receipt {
    let id = attempt.id.clone();
    cancel(host, &id).await.unwrap_or_else(|_| Receipt {
        outcome: Some("unknown"),
        error: Some(
            "Cancellation could not be confirmed. Resume this attempt to check its outcome; do not start another login.",
        ),
        ..Receipt::of(attempt)
    })
}
