//! The sessions of subagents and workflows (upstream `children.ts`).

use paseo_protocol::{ProviderSubagentState, ProviderSubagentStatus};

use super::super::import::{timestamp, user_message};
use super::timeline::{Items, child_outcome};
use super::*;

struct Child {
    state: ProviderSubagentState,
    items: Items,
    cursor: Option<String>,
    /// Whether the last read failed. Muse can refuse one right after it created the child.
    unread: bool,
}

pub(super) struct Children {
    provider: String,
    children: HashMap<String, Child>,
    /// What to report, with the time when it happened.
    events: Vec<(Option<String>, AgentStreamEvent)>,
}

impl Children {
    pub(super) fn new(provider: String) -> Self {
        Self {
            provider,
            children: HashMap::new(),
            events: Vec::new(),
        }
    }

    pub(super) fn take_events(&mut self) -> Vec<(Option<String>, AgentStreamEvent)> {
        std::mem::take(&mut self.events)
    }

    pub(super) fn unread(&self) -> bool {
        self.children.values().any(|child| child.unread)
    }

    /// Follows what an item of the parent tells about its child.
    pub(super) async fn update(&mut self, rpc: &JsonRpcProcess, item: &Value) {
        let kind = item["kind"].as_str().unwrap_or_default();
        let tool = item["tool"].as_str().unwrap_or_default();
        let stands_for_child = matches!(kind, "subagent" | "workflow");
        if !stands_for_child && tool != "workflow" && !tool.starts_with("subagent_") {
            return;
        }
        let Some(id) = text(&item["childSessionId"]) else {
            return;
        };
        if !self.children.contains_key(&id) {
            self.open(rpc, &id, item).await;
        }
        self.read(rpc, &id).await;
        // A tool call is over once the child started, so it says nothing about the outcome.
        let outcome = stands_for_child.then(|| child_outcome(item)).flatten();
        let Some(child) = self.children.get_mut(&id) else {
            return;
        };
        if let Some(outcome) = outcome
            && child.state.status == ProviderSubagentStatus::Running
        {
            child.state.status = outcome;
            let state = child.state.clone();
            self.report(timestamp(&item["recordedAt"]), state);
        }
    }

    async fn open(&mut self, rpc: &JsonRpcProcess, id: &str, item: &Value) {
        let params = json!({ "sessionId": id });
        let response = rpc.request("session/read", params, CONTROL_TIMEOUT).await;
        let session = response.map_or(Value::Null, |mut response| response["session"].take());
        let state = ProviderSubagentState {
            id: id.to_owned(),
            parent_subagent_id: None,
            title: text(&session["title"]).or_else(|| text(&item["role"])),
            description: text(&item["objective"]).or_else(|| text(&item["entryId"])),
            status: ProviderSubagentStatus::Running,
            tool_call_id: text(&item["callId"]).or_else(|| text(&item["itemId"])),
            subtitle: None,
            cwd: text(&session["workspaceRoot"]),
        };
        self.report(timestamp(&item["recordedAt"]), state.clone());
        let child = Child {
            state,
            items: Items::default(),
            cursor: None,
            unread: false,
        };
        self.children.insert(id.to_owned(), child);
    }

    fn report(&mut self, at: Option<String>, subagent: ProviderSubagentState) {
        let provider = self.provider.clone();
        let event = AgentStreamEvent::ProviderSubagentUpserted { provider, subagent };
        self.events.push((at, event));
    }

    pub(super) async fn refresh(&mut self, rpc: &JsonRpcProcess) {
        let ids: Vec<_> = self.children.keys().cloned().collect();
        for id in ids {
            self.read(rpc, &id).await;
        }
    }

    async fn read(&mut self, rpc: &JsonRpcProcess, id: &str) {
        loop {
            let Some(child) = self.children.get_mut(id) else {
                return;
            };
            let mut params = json!({ "sessionId": id, "limit": 1000, "direction": "forward" });
            if let Some(cursor) = &child.cursor {
                params["cursor"] = json!(cursor);
            }
            let before = child.cursor.clone();
            let page = rpc.request("view/page", params, CONTROL_TIMEOUT).await;
            child.unread = page.is_err();
            let page = match page {
                Ok(page) => page,
                Err(error) => {
                    eprintln!("Muse child {id} could not be read: {error}");
                    return;
                }
            };
            for event in page["events"].as_array().into_iter().flatten() {
                let method = event["method"].as_str().unwrap_or_default();
                self.accept(rpc, id, method, &event["params"]).await;
                if let Some(cursor) = text(&event["params"]["viewCursor"])
                    && let Some(child) = self.children.get_mut(id)
                {
                    child.cursor = Some(cursor);
                }
            }
            let next = text(&page["nextCursor"]);
            if next.is_none() || next == before {
                return;
            }
            if let Some(child) = self.children.get_mut(id) {
                child.cursor = next;
            }
        }
    }

    /// An event of a child, which counts only once the parent told about it.
    pub(super) async fn accept(
        &mut self,
        rpc: &JsonRpcProcess,
        id: &str,
        method: &str,
        params: &Value,
    ) {
        let Some(child) = self.children.get_mut(id) else {
            return;
        };
        let item = &params["item"];
        let row = match method {
            "item/started" | "item/updated" | "item/completed" => {
                let (new, row) = child.items.fold(rpc, id, item).await;
                let prompt = (new && item["kind"] == "userMessage")
                    .then(|| text(&item["displayText"]).or_else(|| text(&item["text"])))
                    .flatten();
                row.or_else(|| Some(user_message(prompt?, text(&item["itemId"]))))
            }
            "item/delta" => child.items.delta(params),
            _ => None,
        };
        if let Some(item) = row {
            let event = AgentStreamEvent::ProviderSubagentTimeline {
                provider: self.provider.clone(),
                subagent_id: id.to_owned(),
                item,
            };
            let at = timestamp(&params["item"]["recordedAt"]);
            self.events.push((at, event));
        }
    }

    /// Nothing runs any more.
    pub(super) fn cancel(&mut self) {
        let running = self.children.values_mut();
        let running = running.filter(|child| child.state.status == ProviderSubagentStatus::Running);
        let states: Vec<_> = running
            .map(|child| {
                child.state.status = ProviderSubagentStatus::Canceled;
                child.unread = false;
                child.state.clone()
            })
            .collect();
        for state in states {
            self.report(None, state);
        }
    }
}
