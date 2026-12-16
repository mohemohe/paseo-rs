use crate::paseo_tools::Fixture;
use serde_json::{Value, json};

fn counted(result: &Value, key: &str) -> Vec<Value> {
    assert_eq!(result["isError"], false, "{result}");
    let items = result["structuredContent"][key].as_array().unwrap();
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{key}_count={}\n\n", items.len()))
    );
    items.clone()
}

#[tokio::test]
async fn discovery_matches_client_catalog_and_draft_features() {
    let mut f = Fixture::new(None).await;
    let id = f.id.clone();
    let listed = f.call_tool(&id, "list_providers", json!({})).await;
    let providers = counted(&listed, "providers");
    let claude = providers.iter().find(|p| p["id"] == "claude").unwrap();
    assert_eq!(claude["enabled"], true);
    assert_eq!(claude["status"], "available");
    assert!(!claude["modes"].as_array().unwrap().is_empty());

    let models = f
        .call_tool(&id, "list_models", json!({"provider":"claude"}))
        .await;
    assert_eq!(models["structuredContent"]["provider"], "claude");
    let rows = counted(&models, "models");
    assert!(!rows.is_empty());
    let rpc = f
        .client
        .request(
            json!({"type":"list_provider_models_request","provider":"claude"}),
            "list_provider_models_response",
        )
        .await;
    assert_eq!(json!(rows), rpc["models"]);

    let result = f
        .call_tool(&id, "inspect_provider", json!({"provider":"claude"}))
        .await;
    assert_eq!(result["isError"], false, "{result}");
    let detail = &result["structuredContent"];
    assert_eq!(detail["provider"], "claude");
    assert!(detail.get("id").is_none());
    for key in ["label", "description", "enabled", "status", "modes"] {
        assert_eq!(detail[key], claude[key]);
    }
    assert_eq!(detail.get("selectedModel"), Some(&Value::Null));
    assert!(detail["features"].is_array());

    let model = "claude-opus-5-5";
    let args = json!({"provider":"claude/sonnet","cwd":f.cwd.path(),"settings":{"model":model,"features":{"fast_mode":true}}});
    let result = f.call_tool(&id, "inspect_provider", args).await;
    let detail = &result["structuredContent"];
    assert_eq!(detail["selectedModel"], model);
    let rpc = f.client.request(json!({"type":"list_provider_features_request","draftConfig":{
        "provider":"claude","cwd":f.cwd.path(),"model":model,"providerOptions":{"fast_mode":true}
    }}),"list_provider_features_response").await;
    assert_eq!(detail["features"], rpc["features"]);
    assert!(
        detail["features"]
            .as_array()
            .unwrap()
            .iter()
            .any(|feature| feature["id"] == "fast_mode" && feature["value"] == true)
    );
    f.shutdown().await;
}

#[tokio::test]
async fn profiles_follow_daemon_config() {
    let mut f = Fixture::new(None).await;
    let id = f.id.clone();
    let result = f.call_tool(&id, "list_profiles", json!({})).await;
    assert!(counted(&result, "profiles").is_empty());
    let profiles = json!({"agentProfiles":[{"id":"p","name":"Review","provider":"claude","model":"sonnet","notes":"Review code"}]});
    f.set_config(profiles.clone()).await;
    let result = f.call_tool(&id, "list_profiles", json!({})).await;
    assert_eq!(
        result["structuredContent"],
        json!({"profiles":profiles["agentProfiles"]})
    );
    f.shutdown().await;
}

#[tokio::test]
async fn unknown_provider_is_a_tool_error() {
    let mut f = Fixture::new(None).await;
    let id = f.id.clone();
    for name in ["list_models", "inspect_provider"] {
        let error = f.call_tool(&id, name, json!({"provider":"unknown"})).await;
        assert_eq!(error["isError"], true, "{error}");
        assert!(
            error["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("unknown")
        );
    }
    f.shutdown().await;
}
