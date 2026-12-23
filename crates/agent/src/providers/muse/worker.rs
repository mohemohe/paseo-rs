//! What Muse reports while a session is open.

use paseo_protocol::AgentUsage;

use super::children::Children;
use super::timeline::Items;
use super::*;

/// Muse can lose the live view without a word. Two minutes leave room for slow work.
const SILENCE: Duration = Duration::from_secs(2 * 60);

pub(super) struct Worker {
    link: Arc<Link>,
    items: Items,
    usage: AgentUsage,
    /// How far the session's events are read.
    cursor: Option<String>,
    children: Children,
}

impl Worker {
    pub(super) fn new(link: Arc<Link>, cursor: Option<String>) -> Self {
        Self {
            children: Children::new(link.provider.clone()),
            link,
            items: Items::default(),
            usage: AgentUsage {
                input_tokens: None,
                cached_input_tokens: None,
                output_tokens: None,
                total_cost_usd: None,
                context_window_max_tokens: None,
                context_window_used_tokens: None,
            },
            cursor,
        }
    }

    pub(super) async fn run(mut self, mut incoming: mpsc::UnboundedReceiver<JsonRpcIncoming>) {
        loop {
            let watch = !self.link.state().active.is_empty() || self.children.unread();
            let message = tokio::select! {
                message = incoming.recv() => message,
                () = self.link.started.notified() => continue,
                () = tokio::time::sleep(SILENCE), if watch => {
                    self.read_missed(None).await;
                    self.children.refresh(&self.link.rpc).await;
                    self.report_children();
                    continue;
                }
            };
            match message {
                Some(JsonRpcIncoming::Notification { method, params }) => {
                    if method == "view/gap" {
                        self.read_missed(text(&params["after"])).await;
                    } else {
                        self.accept(&method, &params).await;
                    }
                }
                // Both come as notifications too, which name every request again when it changes.
                Some(JsonRpcIncoming::ServerRequest { id, method, .. }) => {
                    let rpc = &self.link.rpc;
                    let _ = if matches!(method.as_str(), "approval/request" | "userInput/request") {
                        rpc.respond(id, json!({})).await
                    } else {
                        rpc.respond_error(id, -32601, "Unsupported server request")
                            .await
                    };
                }
                Some(JsonRpcIncoming::Exited { exit_code, .. }) => {
                    self.link
                        .state()
                        .ended
                        .get_or_insert(ClaudeProcessState::Exited {
                            code: exit_code,
                            signal: None,
                        });
                    self.children.cancel();
                    self.report_children();
                    return;
                }
                None => return,
            }
        }
    }

    fn report_children(&mut self) {
        for (_, event) in self.children.take_events() {
            self.link.emit(event);
        }
    }

    /// Reads the events after `after`, or after the last one that arrived.
    async fn read_missed(&mut self, after: Option<String>) {
        let Some(mut cursor) = after.or_else(|| self.cursor.clone()) else {
            return;
        };
        loop {
            let params = json!({ "cursor": cursor, "direction": "forward", "limit": 1000 });
            let page = match self.link.request("view/page", params).await {
                Ok(page) => page,
                Err(error) => {
                    eprintln!("Muse view/page failed: {error}");
                    return;
                }
            };
            for event in page["events"].as_array().into_iter().flatten() {
                let method = event["method"].as_str().unwrap_or_default();
                self.accept(method, &event["params"]).await;
            }
            match text(&page["nextCursor"]) {
                Some(next) if next != cursor => cursor = next,
                _ => return,
            }
        }
    }

    async fn accept(&mut self, method: &str, params: &Value) {
        if let Some(id) = params["sessionId"].as_str()
            && id != self.link.session_id
        {
            self.children
                .accept(&self.link.rpc, id, method, params)
                .await;
            self.report_children();
            return;
        }
        // The event of a child names a place in the child's own view.
        if params["subagentOrigin"].is_null()
            && let Some(cursor) = text(&params["viewCursor"])
        {
            self.cursor = Some(cursor);
        }
        let link = self.link.clone();
        match method {
            "item/started" | "item/updated" | "item/completed" => {
                let item = &params["item"];
                let (new, row) = self.items.fold(&link.rpc, &link.session_id, item).await;
                if let Some(row) = row {
                    link.emit(timeline_event(&link.provider, row));
                }
                if new {
                    self.children.update(&link.rpc, item).await;
                    self.report_children();
                }
            }
            "item/delta" => {
                if let Some(row) = self.items.delta(params) {
                    link.emit(timeline_event(&link.provider, row));
                }
            }
            "session/todoListChanged" => {
                let items = params["items"].as_array().into_iter().flatten();
                let items = items
                    .map(|item| {
                        let status = item["status"].as_str().unwrap_or("pending");
                        let shown = item["text"].as_str().unwrap_or_default().to_owned();
                        todo_item(shown, status, text(&item["activeForm"]))
                    })
                    .collect();
                link.emit(timeline_event(
                    &link.provider,
                    AgentTimelineItem::Todo { items },
                ));
            }
            "turn/started" => {
                let (Some(turn), Some(command)) =
                    (params["turnId"].as_str(), params["commandId"].as_str())
                else {
                    return;
                };
                let mut state = link.state();
                if state.sent.contains(command) && state.start_turn(turn) {
                    link.emit(turn_started(&link.provider, Some(turn.to_owned())));
                }
            }
            "turn/completed" => self.end_turn(params),
            "approval/requested" | "approval/updated" => link.approval(params).await,
            "userInput/requested" => link.question(params),
            "approval/resolved" => link.settled(&params["approvalId"]),
            "userInput/settled" => link.settled(&params["userInputId"]),
            "skill/changed" => link.refresh_commands().await,
            "session/tokenUsage" => {
                let used = &params["cumulative"];
                self.usage.input_tokens = used["promptTokens"].as_f64();
                self.usage.output_tokens = used["outputTokens"].as_f64();
                self.usage.cached_input_tokens = used["cacheReadTokens"]
                    .as_f64()
                    .or_else(|| params["usage"]["cachedTokens"].as_f64());
                self.usage.total_cost_usd = (used["cost"]["partial"] == false)
                    .then(|| used["cost"]["usd"].as_f64())
                    .flatten();
                self.report_usage();
            }
            "session/contextUsage" => {
                self.usage.context_window_used_tokens = params["usedTokens"].as_f64();
                self.usage.context_window_max_tokens = params["windowTokens"].as_f64();
                self.report_usage();
            }
            _ => {}
        }
    }

    fn report_usage(&self) {
        self.link.emit(AgentStreamEvent::UsageUpdated {
            provider: self.link.provider.clone(),
            usage: self.usage.clone(),
            turn_id: None,
        });
    }

    fn end_turn(&self, params: &Value) {
        let Some(turn) = text(&params["turnId"]) else {
            return;
        };
        let provider = &self.link.provider;
        if !self.link.state().end_turn(&turn) {
            return;
        }
        let failed = params["error"].is_object() || params["terminal"] == "failed";
        self.link.emit(if params["terminal"] == "cancelled" {
            turn_canceled(provider, Some(turn), "interrupted")
        } else if failed {
            let error = JsonRpcError {
                code: None,
                message: text(&params["error"]["message"])
                    .unwrap_or_else(|| "Muse turn failed".to_owned()),
                data: Some(params["error"].clone()),
            };
            let kind = text(&params["error"]["kind"]);
            turn_failed(provider, Some(turn), describe(&error), kind)
        } else {
            turn_completed(provider, Some(turn))
        });
    }
}
