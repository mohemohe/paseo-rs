#[cfg(unix)]
use crate::services::plugin::supervisor::test_host;
use std::{fs, sync::Arc, time::Duration};

use serde_json::json;

use super::{AgentOpenRequest, PluginHookAgent};
use crate::services::{
    LaunchState,
    daemon_config::DaemonConfigStore,
    password::PasswordStore,
    plugin::{PluginRuntimeController, PluginService},
};

const ID: &str = "tools-test";
const SOURCE: &str = r#"
import { defineRpc } from "@getpaseo/plugin";
import { defineAgentTool } from "@getpaseo/plugin/server";
import { z } from "zod";
const enable = defineRpc({name: "enable", input: z.boolean(), output: z.boolean()});
export default function contribute(server) {
    function attach({ request }) {
        if (request.background) throw new Error("background denied");
        const tool = defineAgentTool({
            name: "note", title: "Note", description: "Add note",
            input: z.object({note: z.string().min(1)}),
            async execute({ note }, { agent }) {
                return {text: note, structuredContent: {id: agent.id, reason: request.reason}};
            }
        });
        return {...request, tools: [...request.tools, tool]};
    }
    let remove = server.addHook("agent.open.before", attach);
    server.handle(enable, enabled => {
        if (enabled) remove = server.addHook("agent.open.before", attach);
        else remove();
        return enabled;
    });
    return () => {};
}
"#;

#[tokio::test]
async fn in_process_agent_tools() {
    exercise_service(PluginRuntimeController::in_process()).await;
}

#[cfg(unix)]
#[tokio::test]
async fn supervised_agent_tools() {
    let Some(host) = test_host("supervised_agent_tools") else {
        return;
    };
    exercise_service(PluginRuntimeController::with_test_host(host)).await;
}

async fn exercise_service(runtime: PluginRuntimeController) {
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("config.json"),
        r#"{"version":1,"pluginsEnabled":true}"#,
    )
    .unwrap();
    let source = home.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(
        source.join("paseo-plugin.json"),
        r#"{"id":"tools-test","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    fs::write(source.join("index.server.ts"), SOURCE).unwrap();
    let launch = LaunchState {
        main_tcp: None,
        main_dual_stack: crate::services::network_tunnel::listeners::ipv6_wildcard_is_dual_stack(),
        password: Arc::new(PasswordStore::load(home.path(), None).unwrap()),
        local_credential: String::new(),
        options: Default::default(),
        started_at: String::new(),
        server_info: Arc::new(
            serde_json::from_value(json!({"status":"server_info","serverId":"test"})).unwrap(),
        ),
    };
    let service = PluginService {
        daemon_config: DaemonConfigStore::new(
            home.path().to_owned(),
            Default::default(),
            runtime.events.clone(),
            &launch,
        ),
        paseo_home: home.path().to_owned(),
        registry: None,
        config_lifecycle: Default::default(),
        managed_source_lifecycle: Default::default(),
        plugin_lifecycles: Default::default(),
        runtime: Arc::new(runtime),
        shutting_down: Default::default(),
        started: Default::default(),
        exits: tokio::sync::Mutex::new(tokio::sync::mpsc::unbounded_channel().1),
    };
    service
        .install_directory(source.to_str().unwrap(), None)
        .await
        .unwrap();
    let providers = service.agent_tool_providers();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].0, ID);
    let instance = providers[0].1;
    let mut request = AgentOpenRequest {
        agent_id: "agent-a".into(),
        workspace_id: None,
        provider: "test".into(),
        cwd: "/workspace".into(),
        reason: "create",
        purpose: "interactive",
        title: None,
        background: true,
        labels: Default::default(),
        metadata: Default::default(),
        capabilities: Default::default(),
        launch: Default::default(),
    };
    assert!(
        service
            .open_agent_tools(ID, instance, &request)
            .await
            .unwrap_err()
            .contains("background denied")
    );
    request.background = false;
    let tools = service
        .open_agent_tools(ID, instance, &request)
        .await
        .unwrap()
        .tools;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "note");
    assert_eq!(tools[0].title.as_deref(), Some("Note"));
    assert_eq!(tools[0].description, "Add note");
    assert_eq!(tools[0].input_schema["properties"]["note"]["minLength"], 1);

    let agent = PluginHookAgent {
        id: request.agent_id.clone(),
        workspace_id: None,
        parent_agent_id: None,
        provider: request.provider.clone(),
        cwd: request.cwd.clone(),
        title: None,
        background: false,
        metadata: Default::default(),
    };
    let call = || service.call_agent_tool(ID, instance, &agent, "note", json!({"note":"ok"}));
    let result = call().await.unwrap();
    assert!(!result.is_error);
    assert_eq!(result.text.as_deref(), Some("ok"));
    assert_eq!(
        result.structured_content,
        Some(json!({"id":"agent-a","reason":"create"}))
    );

    // Detach must still reach workers whose hook has been unregistered.
    for enabled in [false, true] {
        service
            .runtime
            .invoke(ID, "enable", Some(json!(enabled)))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while service.agent_tool_providers().is_empty() == enabled {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        if !enabled {
            service.detach_agent_tools(&agent.id).await;
            let missing = call().await.unwrap();
            assert!(missing.is_error);
            assert_eq!(
                missing.text.as_deref(),
                Some("Agent tool not attached: note")
            );
        }
    }
    assert_eq!(service.agent_tool_providers(), providers);
    service.reload_plugin(ID).await.unwrap();
    assert!(service.agent_tool_providers()[0].1 > instance);
    let unavailable = format!("Plugin is not available: {ID}");
    assert_eq!(call().await.unwrap_err(), unavailable);
    assert_eq!(
        service
            .open_agent_tools(ID, instance, &request)
            .await
            .unwrap_err(),
        unavailable
    );
    service.shutdown().await;
    assert!(service.agent_tool_providers().is_empty());
}
