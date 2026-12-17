use crate::workspace_rpc::{Client, offline};
use paseo_daemon::{
    DaemonHandle,
    integrations::{FakeTunnelProvider, TunnelEvent},
    start_daemon_with_integrations,
};
use paseo_protocol::{TunnelAvailability, TunnelStability};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};

pub(super) const URL: &str = "https://demo.example.test";

pub(super) async fn start_tunnels(home: &Path) -> (DaemonHandle, Arc<FakeTunnelProvider>) {
    let (config, mut integrations) = offline(home);
    let available = TunnelAvailability::Available { detail: None };
    let fake = Arc::new(FakeTunnelProvider::new(
        "demo",
        available.clone(),
        vec![TunnelEvent::Ready {
            url: URL.into(),
            stability: Some(TunnelStability::Ephemeral),
            detail: None,
        }],
    ));
    integrations.tunnels = vec![
        Arc::new(FakeTunnelProvider::new(
            "missing",
            TunnelAvailability::Unavailable {
                reason: "not installed".into(),
                install_url: None,
                fix_hint: None,
            },
            vec![],
        )),
        fake.clone(),
        Arc::new(FakeTunnelProvider::new(
            "broken",
            available,
            vec![TunnelEvent::Error {
                message: "provider failed".into(),
                recoverable: false,
            }],
        )),
    ];
    let daemon = start_daemon_with_integrations(config, integrations)
        .await
        .unwrap();
    (daemon, fake)
}

fn open() -> Value {
    json!({
        "type":"tunnel.exposure.open.request", "providerId":" demo ", "id":" test ",
        "host":" localhost ", "port":8080, "label":"Local server", "slug":"local"
    })
}

#[tokio::test]
async fn providers_and_observed_lifecycle() {
    let home = tempfile::tempdir().unwrap();
    let (daemon, fake) = start_tunnels(home.path()).await;
    let (mut reader, info) =
        Client::connect_with_options(&daemon, Some(json!(["daemon.read"])), true).await;
    assert_eq!(info["features"]["tunnelProviders"], true);
    assert_eq!(info["features"]["workspaceScriptTunnels"], true);
    let mut manager = Client::connect(&daemon, Some(json!(["tunnel.manage"]))).await;
    let result = reader
        .request(
            json!({"type":"tunnel.providers.list.request"}),
            "tunnel.providers.list.response",
        )
        .await;
    let providers = result["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 3);
    assert_eq!(providers[0]["id"], "broken");
    assert_eq!(providers[1]["id"], "demo");
    assert_eq!(providers[1]["availability"], json!({"status":"available"}));
    assert_eq!(providers[2]["id"], "missing");
    assert_eq!(
        providers[2]["availability"],
        json!({"status":"unavailable","reason":"not installed"})
    );

    let initial = reader
        .request(
            json!({"type":"tunnel.exposures.list.request", "observe":true}),
            "tunnel.exposures.list.response",
        )
        .await;
    let sid = initial["subscriptionId"].as_str().unwrap();
    uuid::Uuid::parse_str(sid).unwrap();
    assert_eq!(initial["exposures"], json!([]));
    let opened = manager
        .request(open(), "tunnel.exposure.open.response")
        .await;
    let exposure = &opened["exposure"];
    assert_eq!(exposure["id"], "test");
    assert_eq!(exposure["state"], "ready");
    assert_eq!(exposure["url"], URL);
    assert_eq!(exposure["stability"], "ephemeral");
    let host = exposure["target"]["host"].as_str().unwrap();
    assert!(
        host.parse::<std::net::IpAddr>().is_ok(),
        "restricted exposure must pin a resolved IP, got {host}"
    );
    assert_eq!(exposure["target"]["port"], 8080);
    assert_eq!(exposure["target"]["label"], "Local server");
    assert_eq!(exposure["target"]["slug"], "local");
    let connecting = reader.event("tunnel.exposure.changed").await;
    assert_eq!(connecting["subscriptionId"], sid);
    assert_eq!(connecting["exposure"]["state"], "connecting");
    for field in ["url", "stability", "error", "detail"] {
        assert_eq!(connecting["exposure"].get(field), Some(&Value::Null));
    }
    let ready = reader.event("tunnel.exposure.changed").await;
    assert_eq!(ready["subscriptionId"], sid);
    assert_eq!(&ready["exposure"], exposure);
    assert_eq!(
        manager.request(open(), "rpc_error").await["code"],
        "exposure_duplicate"
    );
    assert_eq!(fake.opens().len(), 1);

    let list = json!({"type":"tunnel.exposures.list.request"});
    assert_eq!(
        manager
            .request(list.clone(), "tunnel.exposures.list.response")
            .await["exposures"],
        json!([exposure])
    );
    let close = json!({"type":"tunnel.exposure.close.request","exposureId":"test"});
    let result = manager
        .request(close.clone(), "tunnel.exposure.close.response")
        .await;
    assert_eq!(result["closed"], true);
    assert_eq!(result["exposureId"], "test");
    let closed = reader.event("tunnel.exposure.changed").await;
    assert_eq!(closed["subscriptionId"], sid);
    assert_eq!(closed["exposure"]["id"], "test");
    assert_eq!(closed["exposure"]["state"], "closed");
    assert_eq!(
        manager
            .request(list, "tunnel.exposures.list.response")
            .await["exposures"],
        json!([])
    );
    assert_eq!(
        manager
            .request(close, "tunnel.exposure.close.response")
            .await["closed"],
        false
    );
    assert_eq!(fake.closes(), ["test"]);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn allows_daemon_listener_target() {
    let home = tempfile::tempdir().unwrap();
    let (daemon, fake) = start_tunnels(home.path()).await;
    // Only a connection that already holds every permission an Unprotected
    // connection receives may expose the daemon's own listener.
    let mut client = Client::connect(&daemon, None).await;
    let port = daemon.local_addr().port();
    for (index, host) in [daemon.local_addr().ip().to_string(), "localhost".into()]
        .into_iter()
        .enumerate()
    {
        let mut request = open();
        request["host"] = json!(host);
        request["port"] = json!(port);
        request["id"] = json!(format!("listener-{index}"));
        let opened = client
            .request(request, "tunnel.exposure.open.response")
            .await;
        assert_eq!(opened["exposure"]["state"], "ready");
        assert_eq!(opened["exposure"]["target"]["port"], port);
    }
    assert_eq!(fake.opens().len(), 2);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn restricted_connection_pins_resolved_provider_target() {
    let home = tempfile::tempdir().unwrap();
    let (daemon, fake) = start_tunnels(home.path()).await;
    let mut client = Client::connect(&daemon, Some(json!(["tunnel.manage"]))).await;
    let port = crate::ports::reserved_addr().port();
    let mut request = open();
    request["host"] = json!("localhost");
    request["port"] = json!(port);
    request["id"] = json!("pinned");
    let opened = client
        .request(request, "tunnel.exposure.open.response")
        .await;
    assert_eq!(opened["exposure"]["state"], "ready");
    let resolved: Vec<String> = tokio::net::lookup_host(("localhost", port))
        .await
        .unwrap()
        .map(|address| address.ip().to_string())
        .collect();
    let opens = fake.opens();
    assert_eq!(opens.len(), 1);
    let target_host = &opens[0].1.host;
    assert_ne!(target_host, "localhost");
    assert!(
        resolved.contains(target_host),
        "{target_host} not in {resolved:?}"
    );
    assert_eq!(opened["exposure"]["target"]["host"], target_host.as_str());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejects_restricted_connection_daemon_listener_target() {
    let home = tempfile::tempdir().unwrap();
    let (daemon, fake) = start_tunnels(home.path()).await;
    let mut client = Client::connect(&daemon, Some(json!(["tunnel.manage"]))).await;
    let port = daemon.local_addr().port();
    for (index, host) in [daemon.local_addr().ip().to_string(), "localhost".into()]
        .into_iter()
        .enumerate()
    {
        let mut request = open();
        request["host"] = json!(host);
        request["port"] = json!(port);
        request["id"] = json!(format!("restricted-{index}"));
        let error = client.request(request, "rpc_error").await;
        assert_eq!(error["code"], "invalid_target");
        assert_eq!(
            error["error"],
            "Tunnel target must not be the daemon's own listener"
        );
    }
    assert!(fake.opens().is_empty());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn open_errors_and_permissions() {
    let home = tempfile::tempdir().unwrap();
    let (daemon, fake) = start_tunnels(home.path()).await;
    let mut reader = Client::connect(&daemon, Some(json!(["daemon.read"]))).await;
    assert_eq!(
        reader.request(open(), "rpc_error").await["code"],
        "access_denied"
    );
    let mut client = Client::connect(&daemon, None).await;
    for (field, value, code) in [
        ("providerId", json!("unknown"), "provider_not_found"),
        ("host", json!("bad-.host"), "invalid_target"),
        ("id", json!(" "), "invalid_target"),
        // The protocol rejects zero while decoding the request.
        ("port", json!(0), "unknown_schema"),
        ("providerId", json!("broken"), "open_failed"),
    ] {
        let mut request = open();
        request[field] = value;
        let error = client.request(request, "rpc_error").await;
        assert_eq!(error["code"], code, "{error}");
        if code == "open_failed" {
            assert_eq!(error["error"], "provider failed");
        }
    }
    assert!(fake.opens().is_empty());
    daemon.shutdown().await.unwrap();
}
