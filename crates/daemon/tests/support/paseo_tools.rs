//! Fixture::new(Some(config)) accepts config.json contents (None for defaults)
//! and starts a temp daemon with a fake Claude agent. The primary agent's id,
//! client, server info, home and cwd are public. initialize(), tools_list()
//! and tools_list_names() read its launch discovery. create_agent() returns
//! another id in the same cwd with its own recording. call_tool(&id, name,
//! args) returns the inner MCP result or JSON-RPC error. set_config(patch)
//! takes the wire config patch. Finish each test with shutdown().await.

use crate::{
    fake_claude,
    workspace_rpc::{Client, offline},
};
use paseo_daemon::{
    DaemonHandle, DaemonIntegrations, DaemonLaunchOptions,
    start_daemon_with_integrations_and_options,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

type Customize = fn(&Path, &mut DaemonIntegrations, &mut DaemonLaunchOptions);

async fn start(home: &Path, customize: Customize) -> DaemonHandle {
    let (config, mut integrations) = offline(home);
    let mut options = DaemonLaunchOptions::default();
    customize(home, &mut integrations, &mut options);
    start_daemon_with_integrations_and_options(config, options, integrations)
        .await
        .unwrap()
}

pub struct Fixture {
    customize: Customize,
    pub id: String,
    pub client: Client,
    pub info: Value,
    pub home: TempDir,
    pub cwd: TempDir,
    pub daemon: DaemonHandle,
    records: HashMap<String, PathBuf>,
}

pub fn recorded_tools(record: &Path) -> Option<Vec<Value>> {
    fs::read_to_string(record.join("stdin.jsonl"))
        .unwrap()
        .lines()
        .find_map(|line| {
            let frame: Value = serde_json::from_str(line).unwrap();
            frame
                .pointer("/response/response/mcp_response/result/tools")?
                .as_array()
                .cloned()
        })
}

impl Fixture {
    pub async fn new(config: Option<Value>) -> Self {
        Self::with_launch(config, |_, _, _| {}).await
    }

    pub async fn with_launch(config: Option<Value>, customize: Customize) -> Self {
        let home = tempfile::tempdir().unwrap();
        let mut config = config.unwrap_or_else(|| json!({}));
        config["agents"]["providers"]["claude"]["command"] = json!([fake_claude::find().unwrap()]);
        fs::write(home.path().join("config.json"), config.to_string()).unwrap();
        let daemon = start(home.path(), customize).await;
        let (client, info) = Client::connect_with_options(&daemon, None, false).await;
        let mut fixture = Self {
            customize,
            id: String::new(),
            client,
            info,
            home,
            cwd: tempfile::tempdir().unwrap(),
            daemon,
            records: HashMap::new(),
        };
        fixture.id = fixture.create_agent().await;
        fixture
    }

    pub async fn create_agent(&mut self) -> String {
        let record = self
            .home
            .path()
            .join(format!("record-{}", self.records.len()));
        let created = self.client.request(json!({
            "type":"agent.create.request","config":{"provider":"claude","cwd":self.cwd.path()},
            "env":{"PASEO_FAKE_CLAUDE_SCRIPT":"mcp","PASEO_FAKE_CLAUDE_RECORD_DIR":record}
        }), "agent.create.response").await;
        assert!(created["error"].is_null(), "{created}");
        let id = created["agent"]["id"].as_str().unwrap().to_owned();
        self.records.insert(id.clone(), record);
        // The fake holds prompts until MCP discovery has completed.
        self.prompt(&id, "ready").await;
        id
    }

    pub fn initialize(&self) -> Value {
        let input = self.caller_stdin();
        let init: Value = serde_json::from_str(input.lines().next().unwrap()).unwrap();
        assert_eq!(init["request"]["subtype"], "initialize");
        init["request"].clone()
    }

    pub fn caller_stdin(&self) -> String {
        fs::read_to_string(self.records[&self.id].join("stdin.jsonl")).unwrap()
    }

    pub fn tools_list(&self) -> Vec<Value> {
        self.tools_list_for(&self.id)
    }

    pub fn tools_list_for(&self, id: &str) -> Vec<Value> {
        recorded_tools(&self.records[id]).expect("tools/list response")
    }

    pub fn tools_list_names(&self) -> Vec<String> {
        self.tools_list()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    }

    pub async fn relist_tools(&mut self, agent_id: &str) -> Vec<String> {
        let input = self.records[agent_id].join("stdin.jsonl");
        let before = fs::read_to_string(&input).unwrap();
        self.prompt(agent_id, "mcp-list:paseo").await;
        let frames = fs::read_to_string(input).unwrap();
        // A provider that started again writes a new file.
        frames
            .strip_prefix(&before)
            .unwrap_or(&frames)
            .lines()
            .filter_map(|line| {
                let frame: Value = serde_json::from_str(line).unwrap();
                let tools = frame
                    .pointer("/response/response/mcp_response/result/tools")?
                    .as_array()?;
                Some(
                    tools
                        .iter()
                        .map(|t| t["name"].as_str().unwrap().to_owned())
                        .collect(),
                )
            })
            .next_back()
            .expect("fresh tools/list response")
    }

    async fn prompt(&mut self, agent_id: &str, text: &str) {
        let sent = self
            .client
            .request(
                json!({
                    "type":"send_agent_message_request","agentId":agent_id,"text":text
                }),
                "send_agent_message_response",
            )
            .await;
        assert_eq!(sent["accepted"], true, "{sent}");
        self.turn_end(agent_id).await;
    }

    async fn turn_end(&mut self, agent_id: &str) {
        loop {
            let stream = self.client.event("agent_stream").await;
            if stream["agentId"] == agent_id && stream["event"]["type"] == "turn_completed" {
                break;
            }
        }
    }

    pub async fn call_tool(&mut self, agent_id: &str, name: &str, args: Value) -> Value {
        let input = self.records[agent_id].join("stdin.jsonl");
        let before = fs::read_to_string(&input).unwrap();
        self.prompt(agent_id, &format!("mcp:paseo:{name} {args}"))
            .await;
        loop {
            let frames = fs::read_to_string(&input).unwrap();
            let answer = frames
                .strip_prefix(&before)
                .unwrap_or(&frames)
                .lines()
                .filter_map(|line| {
                    let frame: Value = serde_json::from_str(line).unwrap();
                    let rpc = frame.pointer("/response/response/mcp_response")?;
                    rpc.get("error").or_else(|| rpc.get("result")).cloned()
                })
                .next_back();
            if let Some(answer) = answer {
                return answer;
            }
            eprintln!("waiting for the MCP response of {name}");
            // The turn that ended was one before, such as for a notice.
            self.turn_end(agent_id).await;
        }
    }

    pub async fn set_config(&mut self, patch: Value) {
        let updated = self
            .client
            .request(
                json!({"type":"set_daemon_config_request","config":patch}),
                "set_daemon_config_response",
            )
            .await;
        assert!(updated["config"].is_object(), "{updated}");
    }

    pub async fn restart(mut self) -> Self {
        drop(self.client);
        self.daemon.shutdown().await.unwrap();
        self.daemon = start(self.home.path(), self.customize).await;
        (self.client, self.info) = Client::connect_with_options(&self.daemon, None, false).await;
        self
    }

    pub async fn shutdown(self) {
        self.daemon.shutdown().await.unwrap();
    }
}
