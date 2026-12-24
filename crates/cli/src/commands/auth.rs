//! `paseo auth`: the sign-ins of plugins (upstream `packages/cli/src/commands/auth`).
mod flow;

use std::io::{self, BufRead as _, IsTerminal as _, Read, Write as _};

use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_protocol::{
    AuthConnectedVia, AuthSignInReason, AuthSource, AuthStatus,
    AuthenticationAttemptRequestPayload, AuthenticationInputRequestPayload,
    AuthenticationListSourcesRequestPayload, AuthenticationSourceRequestPayload,
    AuthenticationStartRequestPayload, SessionInboundMessage, SessionOutboundMessage,
};
use serde_json::{Value, json};

use crate::client::{ClientError, DEFAULT_REQUEST_TIMEOUT, DaemonClient, new_request_id};
use crate::home::{GlobalOptions, resolve_connection_target, select_daemon_target};
use crate::output::{CliError, QuietId, print_output, print_table};

pub(super) use flow::open_browser;
use flow::{Follow, Receipt};

const MAX_INPUT_CHARACTERS: usize = 16384;
/// UTF-8 uses at most four bytes per character, so no valid input is larger than this.
const MAX_INPUT_BYTES: u64 = MAX_INPUT_CHARACTERS as u64 * 4;

pub fn command() -> Command {
    let argument = |id: &'static str| Arg::new(id).value_name(id).required(true);
    let no_open = || {
        Arg::new("no-open")
            .long("no-open")
            .action(ArgAction::SetTrue)
            .help("Print browser links without opening a local browser")
    };
    let sign_in = |name: &'static str, about: &'static str| {
        Command::new(name)
            .about(about)
            .arg(argument("source-id"))
            .arg(
                Arg::new("method")
                    .long("method")
                    .value_name("id")
                    .help("Source method ID (required when several methods exist)"),
            )
            .arg(no_open())
    };
    Command::new("auth")
        .about("Sign in to plugin authentication sources (separate from daemon pairing)")
        .subcommand_required(true)
        .subcommand(Command::new("ls").about("List sources, status and sign-in methods"))
        .subcommand(sign_in("login", "Sign in, wait and respond to prompts"))
        .subcommand(sign_in(
            "start",
            "Start sign-in and return an attempt receipt",
        ))
        .subcommand(
            Command::new("observe")
                .about("Observe or resume the same attempt; does not start a login")
                .arg(argument("attempt-id"))
                .arg(
                    Arg::new("wait")
                        .long("wait")
                        .action(ArgAction::SetTrue)
                        .help("Wait for completion; prompt only on a human TTY"),
                )
                .arg(no_open()),
        )
        .subcommand(
            Command::new("input")
                .about("Submit the current prompt using stdin or a UTF-8 file")
                .arg(argument("attempt-id"))
                .arg(
                    Arg::new("prompt")
                        .long("prompt")
                        .value_name("id")
                        .required(true)
                        .help("Prompt ID from observe; stale prompts are rejected"),
                )
                .arg(
                    Arg::new("stdin")
                        .long("stdin")
                        .action(ArgAction::SetTrue)
                        .help("Read input from a pipe"),
                )
                .arg(
                    Arg::new("file")
                        .long("file")
                        .value_name("path")
                        .help("Read input from a local file"),
                ),
        )
        .subcommand(
            Command::new("cancel")
                .about("Request cancellation; admitted finalization returns too_late")
                .arg(argument("attempt-id")),
        )
        .subcommand(
            Command::new("disconnect")
                .about("Clear local source login; existing sessions can retain issued credentials")
                .arg(argument("source-id")),
        )
        .subcommand(
            Command::new("revoke")
                .about("Revoke remotely and clear local login on success, if supported")
                .arg(argument("source-id")),
        )
}

/// A connection to a host that signs in for plugins.
struct Host {
    client: DaemonClient,
    /// Whether it runs on this computer.
    local: bool,
}

impl Host {
    async fn connect(global: &GlobalOptions) -> Result<Self, CliError> {
        let target = select_daemon_target(global, false)?;
        let connection = resolve_connection_target(&target)?;
        let client = DaemonClient::connect(
            &connection.listen,
            &connection.client_home,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .map_err(ClientError::into_cli_error)?;
        let features = client.server_info().features.as_ref();
        let supported = features.and_then(|features| features.get("pluginAuthentication"));
        if supported != Some(&Value::Bool(true)) {
            client.close().await;
            return Err(CliError::new(
                "UNSUPPORTED_HOST",
                "Update the host to use plugin authentication.",
            ));
        }
        let local = paseo_client::parse_daemon_endpoint(&connection.listen)
            .is_ok_and(|endpoint| endpoint.local);
        Ok(Self { client, local })
    }

    async fn request(
        &mut self,
        message: impl FnOnce(String) -> SessionInboundMessage,
    ) -> Result<SessionOutboundMessage, ClientError> {
        let id = new_request_id();
        self.client.request(message(id.clone()), &id).await
    }

    async fn sources(&mut self) -> Result<Vec<AuthSource>, CliError> {
        let list = |request_id| {
            SessionInboundMessage::AuthenticationListSources(Box::new(
                AuthenticationListSourcesRequestPayload {
                    request_id,
                    subscribe: None,
                },
            ))
        };
        match self.request(list).await {
            Ok(SessionOutboundMessage::AuthenticationListSourcesResponse { payload }) => {
                Ok(payload.sources)
            }
            Ok(_) => Err(unexpected("authentication.list_sources.response")),
            Err(error) => Err(error.into_cli_error()),
        }
    }
}

fn unexpected(response: &str) -> CliError {
    CliError::new(
        "DAEMON_PROTOCOL_ERROR",
        format!("unexpected response to {response}"),
    )
}

/// What a command prints, and its exit code when that is not zero.
enum Outcome {
    Sources(Vec<AuthSource>),
    Attempt(Box<Receipt>, i32),
    Source(Value, i32),
}

impl Outcome {
    fn print(self) -> Result<i32, CliError> {
        match self {
            Self::Sources(sources) => {
                let data = json!(sources);
                print_output(&data, QuietId::Field("id"), || print_sources(&sources))?;
                Ok(0)
            }
            Self::Attempt(receipt, code) => {
                let data = receipt.json();
                print_output(&data, QuietId::Field("attemptId"), || {
                    println!("{}", receipt.describe());
                })?;
                Ok(code)
            }
            Self::Source(data, code) => {
                print_output(&data, QuietId::Field("sourceId"), || {
                    let row = ["sourceId", "status"]
                        .map(|key| data[key].as_str().unwrap_or_default().to_owned());
                    print_table(&[("SOURCE", 0), ("STATUS", 0)], &[row.into()]);
                })?;
                Ok(code)
            }
        }
    }
}

pub async fn run(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let (name, args) = matches.subcommand().expect("clap requires a subcommand");
    // Everything about the input is checked before anything is sent.
    let input = (name == "input").then(|| read_input(args)).transpose()?;
    let mut host = Host::connect(global).await?;
    let outcome = act(&mut host, global, name, args, input).await;
    host.client.close().await;
    let code = outcome?.print()?;
    if code != 0 {
        let _ = io::stdout().flush();
        std::process::exit(code);
    }
    Ok(())
}

async fn act(
    host: &mut Host,
    global: &GlobalOptions,
    name: &str,
    args: &ArgMatches,
    input: Option<String>,
) -> Result<Outcome, CliError> {
    let argument = |id: &str| args.get_one::<String>(id).cloned().unwrap_or_default();
    let human = !global.output.structured() && !global.output.quiet;
    let interactive = human && io::stdin().is_terminal() && io::stderr().is_terminal();
    let follow = |wait: bool| Follow {
        wait,
        human,
        interactive,
        open_browser: wait && interactive && !args.get_flag("no-open"),
    };
    match name {
        "ls" => host.sources().await.map(Outcome::Sources),
        "login" | "start" => {
            let source_id = argument("source-id");
            let method = args.get_one::<String>("method").cloned();
            let Some(method_id) = choose_method(host, &source_id, method, interactive).await?
            else {
                let status = "cancelled before starting";
                let data = json!({"sourceId": source_id, "status": status});
                return Ok(Outcome::Source(data, 130));
            };
            let local = host.local && !args.get_flag("no-open");
            let attempt = start(host, source_id, method_id, local).await?;
            let wait = name == "login";
            if wait && human {
                // Before waiting, so an interrupted login can go on.
                eprintln!(
                    "Attempt {attempt}. Resume: paseo-rs auth observe {attempt} --wait (same target and CLI home)."
                );
            }
            let (receipt, code) = follow(wait).run(host, &attempt).await?;
            Ok(Outcome::Attempt(Box::new(receipt), code))
        }
        "observe" => {
            let (receipt, code) = follow(args.get_flag("wait"))
                .run(host, &argument("attempt-id"))
                .await?;
            Ok(Outcome::Attempt(Box::new(receipt), code))
        }
        "input" => {
            let attempt_id = argument("attempt-id");
            let details =
                format!("Observe {attempt_id} before retrying; the reply may have been lost.");
            let send = |request_id| {
                SessionInboundMessage::AuthenticationInput(Box::new(
                    AuthenticationInputRequestPayload {
                        request_id,
                        attempt_id,
                        prompt_id: argument("prompt"),
                        value: input.unwrap_or_default(),
                    },
                ))
            };
            match host.request(send).await {
                Ok(SessionOutboundMessage::AuthenticationInputResponse { payload }) => {
                    Ok(Outcome::Attempt(Box::new(Receipt::of(payload.attempt)), 0))
                }
                Ok(_) => Err(unexpected("authentication.input.response")),
                Err(error) => {
                    let message = error.to_string();
                    Err(CliError::new("AUTH_INPUT_UNCONFIRMED", message).with_details(details))
                }
            }
        }
        "cancel" => {
            let receipt = flow::cancel(host, &argument("attempt-id"))
                .await
                .map_err(ClientError::into_cli_error)?;
            let code = if receipt.outcome == Some("too_late") {
                2
            } else {
                0
            };
            Ok(Outcome::Attempt(Box::new(receipt), code))
        }
        _ => {
            let source_id = argument("source-id");
            let revoke = name == "revoke";
            let send = |request_id| {
                let payload = Box::new(AuthenticationSourceRequestPayload {
                    request_id,
                    source_id: source_id.clone(),
                });
                if revoke {
                    SessionInboundMessage::AuthenticationRevoke(payload)
                } else {
                    SessionInboundMessage::AuthenticationDisconnect(payload)
                }
            };
            host.request(send)
                .await
                .map_err(ClientError::into_cli_error)?;
            let status = if revoke { "revoked" } else { "disconnected" };
            let data = json!({"sourceId": source_id, "status": status});
            Ok(Outcome::Source(data, 0))
        }
    }
}

/// The method to sign in with. `None` when the person did not choose one.
async fn choose_method(
    host: &mut Host,
    source_id: &str,
    method: Option<String>,
    interactive: bool,
) -> Result<Option<String>, CliError> {
    let sources = host.sources().await?;
    let source = sources
        .into_iter()
        .find(|source| source.metadata.id == source_id)
        .ok_or_else(|| {
            CliError::new(
                "AUTH_SOURCE_MISSING",
                format!("Authentication source unavailable: {source_id}. Use paseo-rs auth ls."),
            )
        })?;
    let methods = &source.metadata.methods;
    let chosen = match (method, methods.as_slice()) {
        (Some(method), _) => method,
        (None, [only]) => only.id.clone(),
        (None, _) if interactive => {
            eprintln!("Sign in to {}", source.metadata.label);
            for (index, method) in methods.iter().enumerate() {
                eprintln!("  {}) {}", index + 1, method.label);
            }
            eprint!("Method [1-{}]: ", methods.len());
            let mut answer = String::new();
            let read = io::stdin().lock().read_line(&mut answer);
            let answer = answer.trim();
            if read.is_err() || answer.is_empty() {
                return Ok(None);
            }
            let number = answer.parse::<usize>().ok();
            let numbered = number.and_then(|number| methods.get(number.checked_sub(1)?));
            numbered.map_or_else(|| answer.to_owned(), |method| method.id.clone())
        }
        (None, _) => String::new(),
    };
    if methods.iter().all(|method| method.id != chosen) {
        let ids: Vec<_> = methods.iter().map(|method| method.id.as_str()).collect();
        return Err(CliError::new(
            "AUTH_METHOD_REQUIRED",
            format!("Choose --method: {}", ids.join(", ")),
        ));
    }
    Ok(Some(chosen))
}

async fn start(
    host: &mut Host,
    source_id: String,
    method_id: String,
    local: bool,
) -> Result<String, CliError> {
    let source = source_id.clone();
    let message = |request_id| {
        SessionInboundMessage::AuthenticationStart(Box::new(AuthenticationStartRequestPayload {
            request_id,
            source_id,
            method_id,
            is_local_client: (!local).then_some(false),
        }))
    };
    match host.request(message).await {
        Ok(SessionOutboundMessage::AuthenticationStartResponse { payload }) => {
            Ok(payload.attempt.id)
        }
        Ok(_) => Err(unexpected("authentication.start.response")),
        Err(ClientError::Shared(
            paseo_client::ClientError::Closed { .. } | paseo_client::ClientError::Connect { .. },
        )) => Err(CliError::new(
            "AUTH_START_UNCONFIRMED",
            "Sign-in start could not be confirmed. Its result is unknown; check source status before starting another login.",
        )
        .with_json_field("details", json!({"sourceId": source}))),
        Err(error) => Err(error.into_cli_error()),
    }
}

fn read_input(args: &ArgMatches) -> Result<String, CliError> {
    let required = |message: &str| CliError::new("AUTH_INPUT_REQUIRED", message);
    let failed = |error: io::Error| CliError::unknown(error.to_string());
    let file = args.get_one::<String>("file");
    let mut bytes = Vec::new();
    match (args.get_flag("stdin"), file) {
        (false, Some(path)) => {
            let file = std::fs::File::open(path).map_err(failed)?;
            file.take(MAX_INPUT_BYTES + 1).read_to_end(&mut bytes)
        }
        (true, None) if io::stdin().is_terminal() => {
            return Err(required(
                "Pipe input to --stdin, use --file, or use auth observe --wait for masked terminal input.",
            ));
        }
        (true, None) => io::stdin()
            .lock()
            .take(MAX_INPUT_BYTES + 1)
            .read_to_end(&mut bytes),
        _ => {
            return Err(required(
                "Select exactly one of --stdin or --file <path>. Values are never accepted as arguments.",
            ));
        }
    }
    .map_err(failed)?;
    let mut value = String::from_utf8_lossy(&bytes).into_owned();
    // Only the end of the line: spaces within a credential are meaningful.
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    if bytes.len() as u64 > MAX_INPUT_BYTES || value.encode_utf16().count() > MAX_INPUT_CHARACTERS {
        return Err(CliError::new(
            "AUTH_INPUT_TOO_LARGE",
            format!("Input exceeds the {MAX_INPUT_CHARACTERS}-character limit."),
        ));
    }
    Ok(value)
}

fn status_and_detail(status: &AuthStatus) -> (&'static str, String) {
    match status {
        AuthStatus::Connected {
            account_label,
            via,
            env_key,
            expires_at,
        } => {
            let via = (*via == Some(AuthConnectedVia::EnvOverride)).then(|| match env_key {
                Some(key) => format!("env_override ({key})"),
                None => "env_override".to_owned(),
            });
            let account: Vec<_> = account_label.iter().chain(&via).cloned().collect();
            let expiry = expires_at.as_ref().map(|at| format!("(expires {at})"));
            let detail: Vec<_> = Some(account.join(" · "))
                .filter(|account| !account.is_empty())
                .into_iter()
                .chain(expiry)
                .collect();
            ("connected", detail.join(" "))
        }
        AuthStatus::SignInRequired { reason } => {
            let reason = match reason {
                AuthSignInReason::Missing => "missing",
                AuthSignInReason::Expired => "expired",
                AuthSignInReason::Rejected => "rejected",
            };
            ("sign_in_required", reason.to_owned())
        }
        AuthStatus::Error { message } => ("error", message.clone()),
        AuthStatus::Unavailable { message } => ("unavailable", message.clone()),
    }
}

fn print_sources(sources: &[AuthSource]) {
    let rows: Vec<_> = sources
        .iter()
        .map(|AuthSource { metadata, status }| {
            let (status, detail) = status_and_detail(status);
            let methods: Vec<_> = metadata
                .methods
                .iter()
                .map(|method| format!("{}: {}", method.id, method.label))
                .collect();
            vec![
                metadata.id.clone(),
                metadata.label.clone(),
                status.to_owned(),
                detail,
                methods.join(", "),
                metadata.supports_revoke.to_string(),
            ]
        })
        .collect();
    let headers = ["SOURCE", "LABEL", "STATUS", "DETAIL", "METHODS", "REVOKE"];
    print_table(&headers.map(|header| (header, 0)), &rows);
}

fn attempt_request(
    request_id: String,
    attempt_id: &str,
) -> Box<AuthenticationAttemptRequestPayload> {
    Box::new(AuthenticationAttemptRequestPayload {
        request_id,
        attempt_id: attempt_id.to_owned(),
    })
}
