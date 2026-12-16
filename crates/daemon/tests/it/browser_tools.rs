use crate::workspace_rpc::{Client, start};
use paseo_daemon::{BrowserExecutionContext, DaemonHandle};
use paseo_protocol::{BrowserAutomationCommand, BrowserAutomationCommandName as Command};
use serde_json::{Value, json};

async fn register(daemon: &DaemonHandle, label: &str) -> Client {
    let mut client = Client::connect(daemon, None).await;
    client
        .request(
            json!({
                "type":"browser.host.register.request","hostKind":"desktop","label":label,
                "instanceId":uuid::Uuid::new_v4().to_string(),
                "supportedCommands":["list_tabs","new_tab","reload"]
            }),
            "browser.host.register.response",
        )
        .await;
    client
}

async fn receive(client: &mut Client, expected: &BrowserAutomationCommand) -> Value {
    loop {
        let message = client.next().await;
        if message["type"] == "browser.automation.execute.request" {
            assert_eq!(message["command"], json!(expected));
            return message["requestId"].clone();
        }
    }
}

async fn reply(client: &mut Client, request_id: Value, result: Value) {
    client
        .send_session(json!({
            "type":"browser.automation.execute.response",
            "payload":{"requestId":request_id,"ok":true,"result":result}
        }))
        .await;
}

#[tokio::test]
async fn multiple_hosts_fan_out_and_preserve_tab_affinity() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut first = register(&daemon, "First").await;
    let mut second = register(&daemon, "Second").await;
    let broker = daemon.browser_tools();
    let hosts = broker.list_hosts();
    assert_eq!(hosts.len(), 2);
    assert_eq!(hosts[0].label, "First");
    assert_eq!(hosts[1].label, "Second");
    assert_ne!(hosts[0].browser_host_id, hosts[1].browser_host_id);
    let new_tab = BrowserAutomationCommand {
        command: Command::NewTab,
        args: json!({}),
    };
    let err = broker
        .execute(new_tab.clone(), Default::default())
        .await
        .unwrap_err();
    assert_eq!(json!(err.code), "browser_host_ambiguous");
    assert!(!err.retryable);
    assert_eq!(json!(err.browser_hosts), json!(hosts));

    let list = BrowserAutomationCommand {
        command: Command::ListTabs,
        args: json!({}),
    };
    let first_tab = uuid::Uuid::new_v4().to_string();
    let second_tab = uuid::Uuid::new_v4().to_string();
    let tabs = |id: &str| {
        json!({"command":"list_tabs","tabs":[{
            "browserId":id,"url":"https://example.com","title":"Example","isActive":true,"isLoading":false
        }]})
    };
    let (out, ()) = tokio::join!(broker.execute(list.clone(), Default::default()), async {
        // Both requests must arrive before either response. Return in reverse order.
        let a = receive(&mut first, &list).await;
        let b = receive(&mut second, &list).await;
        assert_ne!(a, b);
        reply(&mut second, b, tabs(&second_tab)).await;
        reply(&mut first, a, tabs(&first_tab)).await;
    });
    let result = out.unwrap().result;
    let tabs = result["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs[0]["browserId"], first_tab);
    assert_eq!(tabs[0]["browserHost"], json!(hosts[0]));
    assert_eq!(tabs[1]["browserId"], second_tab);
    assert_eq!(tabs[1]["browserHost"], json!(hosts[1]));

    let created_tab = uuid::Uuid::new_v4().to_string();
    let context = BrowserExecutionContext {
        browser_host_id: Some(hosts[1].browser_host_id.clone()),
        ..Default::default()
    };
    let (out, ()) = tokio::join!(broker.execute(new_tab.clone(), context), async {
        let id = receive(&mut second, &new_tab).await;
        let result = json!({
            "command":"new_tab","browserId":created_tab,
            "workspaceId":"wks_a","url":"https://example.com"
        });
        reply(&mut second, id, result).await;
    });
    assert_eq!(out.unwrap().result["browserHost"], json!(hosts[1]));

    for tab in [second_tab, created_tab] {
        let reload = BrowserAutomationCommand {
            command: Command::Reload,
            args: json!({"browserId":tab}),
        };
        let (out, ()) = tokio::join!(broker.execute(reload.clone(), Default::default()), async {
            let id = receive(&mut second, &reload).await;
            reply(&mut second, id, json!({"command":"reload","browserId":tab})).await;
        });
        assert_eq!(out.unwrap().result["browserId"], tab);
    }
    daemon.shutdown().await.unwrap();
}
