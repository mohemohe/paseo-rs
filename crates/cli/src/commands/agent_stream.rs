use super::{connect, days_from_civil, projected_page, resolve_agent};
use crate::{
    client::{ClientError, DEFAULT_REQUEST_TIMEOUT, DaemonClient, Liveness, new_request_id},
    commands::agent_support::format_activity,
    home::GlobalOptions,
    output::{CliError, OutputFormat, print_json},
};
use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_protocol::{
    AgentStreamEvent as Event, AgentTimelineCursor, AgentTimelineItem as Item,
    SessionOutboundMessage as Message,
};
use serde_json::json;
use std::{
    collections::HashMap,
    io::{self, Write},
    time::Duration,
};
use tokio::time::timeout;

fn id_arg() -> Arg {
    Arg::new("id").help("Agent ID (or prefix)")
}

pub(super) fn logs_command() -> Command {
    Command::new("logs")
        .about("View agent activity/timeline")
        .arg(id_arg())
        .arg(
            Arg::new("follow")
                .short('f')
                .long("follow")
                .action(ArgAction::SetTrue)
                .help("Follow log output (streaming)"),
        )
        .arg(
            Arg::new("tail")
                .long("tail")
                .value_name("n")
                .allow_negative_numbers(true)
                .help("Show last n entries"),
        )
        .arg(
            Arg::new("filter")
                .long("filter")
                .value_name("type")
                .help("Filter by event type (tools, text, errors, permissions)"),
        )
        .arg(
            Arg::new("since")
                .long("since")
                .value_name("time")
                .help("Show logs since timestamp"),
        )
}

pub(super) fn attach_command() -> Command {
    Command::new("attach")
        .about("Attach to a running agent's output stream")
        .arg(id_arg())
}

// Compare at Date.parse's millisecond resolution, including numeric UTC offsets.
fn timestamp(raw: &str) -> Option<i64> {
    let number = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse::<i64>().ok())
            .flatten()
    };
    let time = |s: &str, allow_compact: bool| {
        let minute_start = match s.len() {
            4 if allow_compact => 2,
            5 if s.get(2..3)? == ":" => 3,
            _ => return None,
        };
        let h = number(s.get(..2)?)?;
        let m = number(s.get(minute_start..)?)?;
        (h < 24 && m < 60).then_some(h * 60 + m)
    };
    let mut parts = raw.splitn(2, ['T', 't']);
    let date = parts.next()?;
    let rest = parts.next();
    if !matches!(date.len(), 4 | 7 | 10)
        || (rest.is_some() && date.len() != 10)
        || (date.len() >= 7 && date.get(4..5)? != "-")
        || (date.len() == 10 && date.get(7..8)? != "-")
    {
        return None;
    }
    let year = number(date.get(..4)?)?;
    let month = if date.len() >= 7 {
        number(date.get(5..7)?)?
    } else {
        1
    };
    let day = if date.len() == 10 {
        number(date.get(8..)?)?
    } else {
        1
    };
    let days = days_from_civil(year, month, day);
    if !(1..=12).contains(&month)
        || day == 0
        || days >= days_from_civil(year + month / 12, month % 12 + 1, 1)
    {
        return None;
    }
    let Some(rest) = rest else {
        return Some(days * 86_400_000);
    };
    let minutes = time(rest.get(..5)?, false)?;
    let suffix = rest.get(5..)?;
    let (seconds, mut zone) = if let Some(tail) = suffix.strip_prefix(':') {
        (number(tail.get(..2)?)?, tail.get(2..)?)
    } else {
        if suffix.starts_with('.') {
            return None;
        }
        (0, suffix)
    };
    if seconds >= 60 {
        return None;
    }
    let mut ms = 0;
    if let Some(frac) = zone.strip_prefix('.') {
        let len = frac.bytes().take_while(u8::is_ascii_digit).count();
        if len == 0 {
            return None;
        }
        for (digit, weight) in frac.bytes().take(len).zip([100, 10, 1]) {
            ms += i64::from(digit - b'0') * weight;
        }
        zone = &frac[len..];
    }
    let offset = match zone {
        "" => {
            let local = format!("{date}T{}:{seconds:02}", rest.get(..5)?);
            return Some(local_seconds(&local)? * 1000 + ms);
        }
        "Z" | "z" => 0,
        _ if zone.starts_with('+') => time(&zone[1..], true)?,
        _ if zone.starts_with('-') => -time(&zone[1..], true)?,
        _ => return None,
    };
    Some(((days * 1440 + minutes - offset) * 60 + seconds) * 1000 + ms)
}

// Only zone-less date-times need the host's time zone and historical DST rules.
fn local_seconds(local: &str) -> Option<i64> {
    let mut command = std::process::Command::new("/bin/date");
    #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
    command.args(["-j", "-f", "%Y-%m-%dT%H:%M:%S", local, "+%s"]);
    #[cfg(not(any(target_vendor = "apple", target_os = "freebsd")))]
    command.args(["-d", local, "+%s"]);
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    std::str::from_utf8(&output.stdout)
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn parse_tail(raw: &str) -> Result<usize, CliError> {
    let s = raw.trim_start();
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    let n = digits.bytes().take_while(u8::is_ascii_digit).count();
    digits[..n]
        .parse()
        .ok()
        .filter(|v| !s.starts_with('-') || *v == 0)
        .ok_or_else(|| {
            CliError::new("INVALID_TAIL", format!("Invalid --tail value: {raw}"))
                .with_details("Usage: --tail <n> (where n is >= 0)")
        })
}

#[derive(Default)]
struct Options {
    attach: bool,
    json: bool,
    tail: Option<usize>,
    since: Option<i64>,
    filter: Option<String>,
}

impl Options {
    fn includes(&self, date: &str) -> bool {
        self.since
            .is_none_or(|start| timestamp(date).is_some_and(|t| t >= start))
    }

    fn matches(&self, item: &Item) -> bool {
        let Some(filter) = self.filter.as_deref() else {
            return true;
        };
        let kind = match item {
            Item::UserMessage { .. } => "user_message",
            Item::AssistantMessage { .. } => "assistant_message",
            Item::Reasoning { .. } => "reasoning",
            Item::ToolCall { .. } => "tool_call",
            Item::Todo { .. } => "todo",
            Item::Error { .. } => "error",
            Item::Notification { .. } => "notification",
            Item::Compaction { .. } => "compaction",
            Item::Plugin { .. } => "plugin",
            Item::ProviderSwitch { .. } => "provider_switch",
        };
        match filter {
            "tools" => kind == "tool_call",
            "text" => matches!(kind, "user_message" | "assistant_message" | "reasoning"),
            "errors" => kind == "error",
            "permissions" => kind.contains("permission"),
            other => kind.contains(other),
        }
    }
}

fn disconnected(e: &CliError) -> bool {
    matches!(
        e.code.as_str(),
        "DAEMON_UNREACHABLE" | "DAEMON_CONNECTION_LOST"
    )
}

pub(super) async fn run(
    name: &str,
    args: &ArgMatches,
    global: &GlobalOptions,
) -> Result<(), CliError> {
    // Upstream prints usage, missing-agent and operation failures directly even
    // in JSON mode. Structured timestamp and disconnect errors use the CLI renderer.
    let result = execute(name, args, global).await;
    if let Err(error) = &result
        && matches!(
            error.code.as_str(),
            "AGENT_ID_REQUIRED"
                | "AGENT_NOT_FOUND"
                | "INVALID_TAIL"
                | "LOGS_FAILED"
                | "ATTACH_FAILED"
        )
    {
        eprintln!("Error: {}", error.message);
        if let Some(details) = &error.details {
            eprintln!("{details}");
        }
        std::process::exit(1);
    }
    result
}

async fn execute(name: &str, args: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let attach = name == "attach";
    let usage = if attach {
        "Usage: paseo attach <id>"
    } else {
        "Usage: paseo agent logs <id>"
    };
    let identifier = args
        .get_one::<String>("id")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CliError::new("AGENT_ID_REQUIRED", "Agent ID required").with_details(usage)
        })?;
    let mut opts = Options {
        attach,
        ..Default::default()
    };
    if !attach {
        opts.json = global.output.format == OutputFormat::Json;
        opts.filter = args.get_one::<String>("filter").map(|s| s.to_lowercase());
        if let Some(raw) = args.get_one::<String>("since") {
            opts.since = Some(timestamp(raw).ok_or_else(|| {
                CliError::new("INVALID_TIMESTAMP", format!("Invalid --since value: {raw}"))
                    .with_details("Use a timestamp such as 2026-01-01T00:00:00Z.")
            })?);
        }
    }
    let mut client = connect(global).await?;
    let result = async {
        let id = resolve_agent(&mut client, identifier).await?.id;
        if !attach {
            opts.tail = args
                .get_one::<String>("tail")
                .map(|s| parse_tail(s))
                .transpose()?;
            if !args.get_flag("follow") {
                return one_shot(&mut client, &id, &opts).await;
            }
        }
        live(&mut client, &id, &opts).await
    }
    .await;
    client.close().await;
    result.map_err(|e| match e.code.as_str() {
        "AGENT_NOT_FOUND" => CliError::new(
            "AGENT_NOT_FOUND",
            format!("No agent found matching: {identifier}"),
        )
        .with_details("Use `paseo ls` to list available agents"),
        "INVALID_TAIL" => e,
        _ if disconnected(&e) => {
            CliError::new("DAEMON_CONNECTION_LOST", "Lost connection to the daemon.")
                .with_details("Check that the daemon is running and run the command again.")
        }
        _ if attach => CliError::new("ATTACH_FAILED", format!("Failed to attach to agent: {e}")),
        _ => CliError::new("LOGS_FAILED", format!("Failed to get logs: {e}")),
    })
}

async fn one_shot(client: &mut DaemonClient, id: &str, opts: &Options) -> Result<(), CliError> {
    // Filtering and projection can change the number of visible rows across pages.
    let count =
        if opts.tail == Some(0) || (opts.json && opts.since.is_none() && opts.filter.is_none()) {
            opts.tail
        } else {
            None
        };
    let mut items = Vec::new();
    let mut cursor: Option<AgentTimelineCursor> = None;
    let mut page_size = 200;
    while count.is_none_or(|n| items.len() < n) {
        let limit = count.map_or(page_size, |n| page_size.min(n - items.len()));
        let page = match projected_page(
            client,
            id,
            cursor.clone(),
            limit as u64,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        {
            Err(e) if e.message == "Logical message too large" => {
                if limit == 1 {
                    return Err(CliError::unknown(
                        "A timeline page exceeds the transport size limit even at limit 1.",
                    ));
                }
                page_size = limit / 2;
                continue;
            }
            result => result?,
        };
        if page.reset
            || page.stale_cursor
            || page.gap
            || cursor.as_ref().is_some_and(|c| c.epoch != page.epoch)
        {
            return Err(CliError::unknown(
                "Timeline changed while reading history; retry the command.",
            ));
        }
        let start = page.start_cursor.0;
        if (page.has_older && start.is_none())
            || start.as_ref().is_some_and(|s| {
                s.epoch != page.epoch
                    || s.seq == 0
                    || page.entries.first().is_some_and(|e| s.seq > e.seq_start)
                    || cursor.as_ref().is_some_and(|c| s.seq >= c.seq)
            })
        {
            return Err(CliError::unknown(
                "Invalid timeline cursor while reading history.",
            ));
        }
        items.extend(
            page.entries
                .into_iter()
                .rev()
                .filter(|e| opts.includes(&e.timestamp) && opts.matches(&e.item))
                .map(|e| e.item),
        );
        if !page.has_older {
            break;
        }
        cursor = start;
    }
    items.reverse();
    let items = select(items, opts, usize::MAX);
    if opts.json {
        return print_json(&json!({"agentId":id,"items":items}));
    }
    if opts.tail != Some(0) {
        println!(
            "{}",
            format_activity(&items)
                .as_deref()
                .unwrap_or("No activity to display.")
        );
    }
    Ok(())
}

fn select(mut items: Vec<Item>, opts: &Options, default: usize) -> Vec<Item> {
    if !opts.json && !opts.attach {
        items = project(items);
    }
    let start = items.len().saturating_sub(opts.tail.unwrap_or(default));
    items.drain(..start);
    items
}

// Re-project after filters remove intervening rows, before applying the human tail.
fn project(items: Vec<Item>) -> Vec<Item> {
    let mut rows: Vec<Item> = Vec::new();
    let mut identities = HashMap::new();
    for item in items {
        let identity = match &item {
            Item::ToolCall { call_id, .. } => Some(call_id.clone()),
            Item::Plugin { plugin_id, id, .. } => Some(format!("{}/{id}", plugin_id.as_str())),
            _ => None,
        };
        if let Some(key) = identity {
            let index = *identities.entry(key).or_insert(rows.len());
            if index < rows.len() {
                rows[index] = item;
                continue;
            }
        }
        match &item {
            Item::AssistantMessage { text, message_id } => {
                let previous = if message_id.is_some() {
                    rows.iter_mut()
                        .rev()
                        .find(|i| !matches!(i, Item::UserMessage { .. }))
                } else {
                    rows.last_mut()
                };
                if let Some(Item::AssistantMessage {
                    text: prev,
                    message_id: id,
                }) = previous
                    && (message_id.is_none() || message_id == id)
                {
                    prev.push_str(text);
                    continue;
                }
            }
            Item::Reasoning { text } => {
                if let Some(Item::Reasoning { text: prev }) = rows.last_mut() {
                    prev.push_str(text);
                    continue;
                }
            }
            _ => {}
        }
        rows.push(item);
    }
    rows
}

#[derive(Default)]
struct Transcript {
    pending: Option<Fragment>,
    tools: HashMap<String, String>,
}
struct Fragment {
    thought: bool,
    turn: Option<String>,
    message: Option<String>,
    whitespace: String,
    emitted: bool,
}

impl Transcript {
    fn finish(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.pending.take().is_some_and(|p| p.emitted) {
            writeln!(out)?;
        }
        Ok(())
    }

    fn end(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.tools.clear();
        self.finish(out)
    }

    fn row(&mut self, out: &mut impl Write, item: &Item) -> io::Result<()> {
        if let Some(line) = format_activity([item]) {
            if let Item::ToolCall { call_id, .. } = item
                && self.tools.insert(call_id.clone(), line.clone()).as_ref() == Some(&line)
            {
                return Ok(());
            }
            writeln!(out, "{line}")?;
        }
        Ok(())
    }

    fn push(&mut self, out: &mut impl Write, item: &Item, turn: Option<&str>) -> io::Result<()> {
        let (thought, text, message) = match item {
            Item::AssistantMessage { text, message_id } => (false, text, message_id.as_deref()),
            Item::Reasoning { text } => (true, text, None),
            _ => {
                self.finish(out)?;
                return self.row(out, item);
            }
        };
        if self.pending.as_ref().is_some_and(|p| {
            p.thought != thought
                || p.turn.as_deref() != turn
                || (message.is_some() && p.message.as_deref() != message)
        }) {
            self.finish(out)?;
        }
        let p = self.pending.get_or_insert_with(|| Fragment {
            thought,
            turn: turn.map(str::to_owned),
            message: message.map(str::to_owned),
            whitespace: String::new(),
            emitted: false,
        });
        // Keep only trailing whitespace until the next fragment confirms it is internal.
        let text = if p.emitted {
            text.as_str()
        } else {
            text.trim_start()
        };
        let body = text.trim_end();
        if !body.is_empty() {
            if !p.emitted && thought {
                write!(out, "[Thought] ")?;
            }
            write!(out, "{}{body}", p.whitespace)?;
            p.emitted = true;
            p.whitespace.clear();
        }
        p.whitespace.push_str(&text[body.len()..]);
        Ok(())
    }
}

fn attach_item(out: &mut impl Write, item: &Item) -> io::Result<()> {
    match item {
        Item::AssistantMessage { text, .. } => write!(out, "{text}")?,
        Item::Reasoning { text } => writeln!(out, "\n[Reasoning] {text}")?,
        Item::ToolCall { name, status, .. } => writeln!(
            out,
            "\n[Tool: {name}] {}",
            json!(status).as_str().unwrap_or("started")
        )?,
        Item::Todo { items } => writeln!(
            out,
            "\n[Todo] {}/{} completed",
            items.iter().filter(|i| i.completed).count(),
            items.len()
        )?,
        Item::UserMessage { text, .. } => writeln!(out, "\n[User] {text}")?,
        Item::Error { message } => eprintln!("\n[Error] {message}"),
        _ => {}
    }
    Ok(())
}

fn attach_event(out: &mut impl Write, event: &Event) -> io::Result<()> {
    match event {
        Event::Timeline { item, .. } => attach_item(out, item)?,
        Event::PermissionRequested { request, .. } => {
            writeln!(out, "\n[Permission Required] {}", request.name)?;
            if let Some(desc) = request.description.as_deref().filter(|s| !s.is_empty()) {
                writeln!(out, "  {desc}")?;
            }
        }
        Event::PermissionResolved { resolution, .. } => {
            let behavior = match resolution {
                paseo_protocol::AgentPermissionResponse::Allow { .. } => "allow",
                paseo_protocol::AgentPermissionResponse::Deny { .. } => "deny",
            };
            writeln!(out, "\n[Permission {behavior}]")?;
        }
        Event::TurnFailed { error, .. } => eprintln!("\n[Turn Failed] {error}"),
        Event::AttentionRequired { reason, .. } => writeln!(
            out,
            "\n[Attention Required: {}]",
            json!(reason).as_str().unwrap_or_default()
        )?,
        _ => {}
    }
    Ok(())
}

struct Viewer<'a> {
    opts: &'a Options,
    id: &'a str,
    out: io::Stdout,
    transcript: Transcript,
    subscription: Option<String>,
    ready: bool,
}

impl Viewer<'_> {
    fn notice(&mut self, text: &str) -> io::Result<()> {
        if self.opts.json {
            eprintln!("\n{text}");
        } else {
            writeln!(self.out, "\n{text}")?;
        }
        Ok(())
    }

    fn render(&mut self, msg: Message) -> io::Result<()> {
        let matches = |id: &str, sub: &Option<String>| {
            id == self.id && (self.subscription.is_none() || *sub == self.subscription)
        };
        match msg {
            Message::AgentTimelineReplacement { payload }
                if matches(&payload.agent_id, &payload.subscription_id) =>
            {
                self.transcript.end(&mut self.out)?;
                self.notice("[Timeline replaced; earlier output is no longer current]")?;
            }
            Message::AgentTimelineRewind { payload }
                if matches(&payload.agent_id, &payload.subscription_id) =>
            {
                self.transcript.end(&mut self.out)?;
                self.notice(
                    "[Conversation rewound; output since the rewound message is no longer current]",
                )?;
            }
            Message::AgentStream { payload }
                if matches(&payload.agent_id, &payload.subscription_id) =>
            {
                if self.opts.attach {
                    attach_event(&mut self.out, &payload.event)?;
                } else {
                    match &payload.event {
                        Event::Timeline { item, turn_id, .. }
                            if self.opts.includes(&payload.timestamp) =>
                        {
                            if !self.opts.matches(item) {
                                self.transcript.finish(&mut self.out)?;
                            } else if self.opts.json {
                                writeln!(self.out, "{}", json!(item))?;
                            } else {
                                self.transcript
                                    .push(&mut self.out, item, turn_id.as_deref())?;
                            }
                        }
                        Event::TurnCompleted { .. }
                        | Event::TurnFailed { .. }
                        | Event::TurnCanceled { .. } => self.transcript.end(&mut self.out)?,
                        _ => {}
                    }
                }
            }
            _ => return Ok(()),
        }
        self.out.flush()
    }

    async fn subscribe(
        &mut self,
        client: &mut DaemonClient,
        live: &mut Liveness,
    ) -> Result<(), CliError> {
        if !client.takes_timeline_subscriptions() {
            return Ok(());
        }
        let request = new_request_id();
        client
            .send(paseo_client::timeline_subscription_request(
                &request,
                vec![self.id.to_owned()],
            ))
            .await
            .map_err(ClientError::into_cli_error)?;
        // Unlike request(), preserve events received before the subscription acknowledgement.
        let mut early = Vec::new();
        loop {
            match client
                .next_session_message_answering_live(Some(&request), live)
                .await
                .map_err(ClientError::into_cli_error)?
            {
                Message::AgentTimelineSetSubscriptionResponse { payload }
                    if payload.request_id == request =>
                {
                    self.subscription = client
                        .accept_subscription_id(payload.subscription_id.as_deref())
                        .map_err(ClientError::into_cli_error)?;
                    break;
                }
                msg @ (Message::AgentStream { .. }
                | Message::AgentTimelineReplacement { .. }
                | Message::AgentTimelineRewind { .. }) => early.push(msg),
                _ => {}
            }
        }
        for msg in early {
            self.render(msg).map_err(output_error)?;
        }
        Ok(())
    }

    async fn watch(&mut self, client: &mut DaemonClient) -> Result<(), CliError> {
        let short: String = self.id.chars().take(7).collect();
        if self.opts.attach {
            writeln!(
                self.out,
                "Fetching history for agent {short}...\n(Press Ctrl+C to detach)\n"
            )
            .map_err(output_error)?;
        }
        match projected_page(client, self.id, None, 0, Duration::from_secs(2)).await {
            Ok(page) => {
                let items = page
                    .entries
                    .into_iter()
                    .filter(|e| self.opts.includes(&e.timestamp) && self.opts.matches(&e.item))
                    .map(|e| e.item)
                    .collect();
                for item in select(
                    items,
                    self.opts,
                    if self.opts.attach { usize::MAX } else { 10 },
                ) {
                    if self.opts.attach {
                        attach_item(&mut self.out, &item)
                    } else if self.opts.json {
                        writeln!(self.out, "{}", json!(item))
                    } else {
                        self.transcript.row(&mut self.out, &item)
                    }
                    .map_err(output_error)?;
                }
                self.out.flush().map_err(output_error)?;
            }
            Err(e) if disconnected(&e) => return Err(e),
            Err(e) => eprintln!("Warning: failed to fetch existing timeline {e}"),
        }
        let mut live = Liveness::new();
        timeout(DEFAULT_REQUEST_TIMEOUT, self.subscribe(client, &mut live))
            .await
            .map_err(|_| CliError::unknown("Timeline subscription timed out."))??;
        self.ready = true;
        if self.opts.attach {
            writeln!(self.out, "Attached to agent {short}.").map_err(output_error)?;
        } else {
            let label = match self.opts.tail.unwrap_or(10) {
                0 => "no history".into(),
                1 => "last 1 entry".into(),
                n => format!("last {n} entries"),
            };
            self.notice(&format!(
                "--- Following logs ({label}; Ctrl+C to stop) ---\n"
            ))
            .map_err(output_error)?;
        }
        loop {
            let msg = client
                .next_session_message_answering_live(None, &mut live)
                .await
                .map_err(ClientError::into_cli_error)?;
            self.render(msg).map_err(output_error)?;
        }
    }
}

fn output_error(e: io::Error) -> CliError {
    if e.kind() == io::ErrorKind::BrokenPipe {
        CliError::new("BROKEN_PIPE", e.to_string())
    } else {
        CliError::unknown(e.to_string())
    }
}

async fn stop() -> io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {result=tokio::signal::ctrl_c()=>result,_=term.recv()=>Ok(())}
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

async fn live(client: &mut DaemonClient, id: &str, opts: &Options) -> Result<(), CliError> {
    let mut viewer = Viewer {
        opts,
        id,
        out: io::stdout(),
        transcript: Transcript::default(),
        subscription: None,
        ready: false,
    };
    let result = tokio::select! {
        biased;
        signal=stop()=>signal.map_err(output_error),
        result=viewer.watch(client)=>result,
    };
    let _ = viewer.transcript.end(&mut viewer.out);
    if opts.attach && viewer.ready && result.is_ok() {
        let _ = writeln!(viewer.out, "\n\nDetaching from agent...");
    }
    if viewer.ready && client.takes_timeline_subscriptions() {
        let request = new_request_id();
        let release = match viewer.subscription {
            Some(sub) => paseo_client::subscription_release_request(&request, &sub),
            None => paseo_client::timeline_subscription_request(&request, vec![]),
        };
        let _ = timeout(Duration::from_secs(1), client.send(release)).await;
    }
    result.or_else(|e| {
        if e.code == "BROKEN_PIPE" {
            Ok(())
        } else {
            Err(e)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_accepts_partial_dates_and_minute_precision() {
        for date in [
            "1970",
            "1970-01",
            "1970-01-01",
            "1970-01-01T00:00Z",
            "1970-01-01T09:00+09:00",
            "1969-12-31T19:00-05:00",
        ] {
            assert_eq!(timestamp(date), Some(0), "{date}");
        }
        assert_eq!(timestamp("2026-12-15"), Some(1_797_292_800_000));
        assert_eq!(timestamp("2026-12-15T09:00Z"), Some(1_797_325_200_000));
        let local = timestamp("2026-12-15T09:00").unwrap();
        assert_eq!(timestamp("2026-12-15T09:00:01"), Some(local + 1000));
        assert_eq!(timestamp("2026-12-15T09:00:01.123"), Some(local + 1123));
        for bad in [
            "2026-13",
            "2026-02-29",
            "2026-12-15T",
            "2026-12-15T09:60Z",
            "2026-12-15T09:00.123Z",
            "2026-12-15T09:00+09:60",
            "2026-12-15T09:00+0960",
            "2026-12-15T09:00-2400",
            "2026-12-15T09:00+090",
            "2026-12-15T0900+0900",
        ] {
            assert_eq!(timestamp(bad), None, "{bad}");
        }
    }

    #[test]
    fn since_accepts_compact_offsets_at_each_time_precision() {
        for precision in ["", ":17", ":17.123"] {
            for (compact, extended) in [("+0900", "+09:00"), ("-0530", "-05:30")] {
                let local = format!("2026-12-15T09:00{precision}");
                let expected = timestamp(&format!("{local}{extended}")).unwrap();
                let input = format!("{local}{compact}");
                assert_eq!(timestamp(&input), Some(expected), "{input}");
            }
        }
    }

    #[test]
    fn since_compares_instants_inclusively() {
        let opts = Options {
            since: timestamp("2024-02-29T09:00:00.12+09:00"),
            ..Default::default()
        };
        assert!(opts.includes("2024-02-29T00:00:00.120Z"));
        assert!(!opts.includes("2024-02-28T19:00:00.119-05:00"));
        assert!(timestamp("2025-02-29T00:00:00Z").is_none());
        assert!(timestamp("2024-01-01T00:00:00+24:00").is_none());
    }

    #[test]
    fn fragments_preserve_internal_whitespace_and_turn_boundaries() {
        let mut writer = Transcript::default();
        let mut out = Vec::new();
        for (turn, text) in [
            ("1", "   th"),
            ("1", "inking "),
            ("1", "  "),
            ("1", "again  "),
            ("2", " new"),
        ] {
            writer
                .push(&mut out, &Item::Reasoning { text: text.into() }, Some(turn))
                .unwrap();
        }
        writer.end(&mut out).unwrap();
        assert_eq!(out, b"[Thought] thinking   again\n[Thought] new\n");
    }

    #[test]
    fn human_tail_counts_merged_rows() {
        let items = ["Hel", "lo"].map(|text| Item::AssistantMessage {
            text: text.into(),
            message_id: None,
        });
        let opts = Options {
            tail: Some(1),
            ..Default::default()
        };
        assert_eq!(
            format_activity(&select(items.to_vec(), &opts, 10)).as_deref(),
            Some("Hello")
        );
        assert_eq!(parse_tail("2rows").unwrap(), 2);
    }
}
