//! Copies of a plugin's provider with their own settings, secrets and directory (upstream
//! `plugins/provider-instances.e2e.test.ts`).
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use crate::plugin_provider::{AGENT, Fixture, wait_for_plugin};
use crate::workspace_rpc::{Client, start};

const BASE: &str = "example-acp";
const WORK: &str = "instance-work";

const PLUGIN: &str = r#"
import { appendFileSync, existsSync, writeFileSync } from "node:fs";
import path from "node:path";
import { z } from "zod";
import { runAcpProvider } from "@getpaseo/plugin/server/acp";

const log = (entry) => appendFileSync(LOG, JSON.stringify(entry) + "\n");
const instance = {
  instanceSettings: {
    // The schema, not the field, decides that an unset mode means an API key.
    schema: z.object({
      mode: z.enum(["login", "api_key"]).default("api_key"),
      region: z.string().default("eu"),
    }),
    fields: [
      { type: "select", key: "mode", label: "Sign-in", options: [
        { value: "login", label: "Login" }, { value: "api_key", label: "API key" }] },
      { type: "text", key: "region", label: "Region" },
      { type: "secret", key: "apiKey", label: "API key", required: true,
        visibleWhen: { key: "mode", equals: "api_key" } },
      { type: "secret", key: "token", label: "Token" },
    ],
  },
  resolveInstance: (ctx) => {
    log({ resolve: ctx.id, base: ctx.baseProvider, env: ctx.env });
    return {
      env: {
        FIXTURE_ID: ctx.id,
        FIXTURE_DIR: ctx.instanceDir ?? "",
        FIXTURE_REGION: String(ctx.settings.region),
        FIXTURE_KEY: ctx.secrets.apiKey ?? "",
        FIXTURE_SHARED: "hook",
      },
      unsetEnv: ["CARGO_MANIFEST_DIR"],
      args: ["--home", ctx.instanceDir ?? "none"],
    };
  },
  prepareInstance: async (ctx) => {
    if (ctx.instanceDir) writeFileSync(path.join(ctx.instanceDir, "prepared"), "yes");
  },
  cleanupInstance: async (ctx, resolved) => {
    log({ cleanup: ctx.id, dirExisted: existsSync(ctx.instanceDir ?? "none"),
      secrets: ctx.secrets, resolved });
  },
};
export default function contribute(server) {
  server.registerProvider({
    ...runAcpProvider({
      id: "example-acp",
      label: "Example ACP",
      command: ["example-acp", "--stdio"],
    }),
    getCatalogCacheKey: async () => "shared",
    instance,
  });
  server.registerUsageSource({
    id: "example-usage", label: "Example", provider: "example-acp", input: z.null(),
    locatorEnvKeys: ["FIXTURE_KEY"],
    async discover(scope) {
      log({ discover: scope.kind, key: scope.env?.FIXTURE_KEY });
      return [];
    },
    async fetch() { throw new Error("nothing to fetch"); },
  });
  server.registerProvider({
    ...runAcpProvider({ id: "other-acp", label: "Other ACP", command: ["no-such-other-acp"] }),
    instance: { resolveInstance: () => ({}) },
  });
  server.registerProvider(runAcpProvider({
    id: "plain-acp", label: "Plain ACP", command: ["no-such-plain-acp"],
  }));
  server.registerUsageSource({
    id: "plain-usage", label: "Plain", provider: "plain-acp", input: z.null(),
    locatorEnvKeys: ["PLAIN_KEY"],
    async discover(scope) {
      log({ plain: scope.kind, key: scope.env?.PLAIN_KEY, launch: scope.launch });
      return [];
    },
    async fetch() { throw new Error("nothing to fetch"); },
  });
  return () => {};
}
"#;

fn fixture() -> (Fixture, PathBuf) {
    let f = Fixture::new(true);
    let root = f.home.path().to_owned();
    let log = root.join("calls.jsonl");
    let source = PLUGIN.replace("LOG", &json!(log).to_string());
    fs::write(root.join("acp-example/index.server.ts"), source).unwrap();
    let agent = AGENT.replace(
        r#""marker": os"#,
        r#""env": {k: v for k, v in os.environ.items() if k.startswith("FIXTURE_") or k == "CARGO_MANIFEST_DIR"}, "marker": os"#,
    );
    fs::write(root.join("fake-acp"), agent).unwrap();
    (f, log)
}

fn calls(log: &PathBuf, kind: &str, id: &str) -> Vec<Value> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|call| call[kind] == id)
        .collect()
}

async fn configure(client: &mut Client, patch: Value) {
    let answer = client
        .request(
            json!({"type": "set_daemon_config_request", "config": patch}),
            "set_daemon_config_response",
        )
        .await;
    assert!(answer["config"].is_object(), "{answer}");
}

async fn set_secrets(client: &mut Client, provider: &str, secrets: Value) -> Value {
    client
        .request(
            json!({"type": "provider.instance.secrets.set.request", "provider": provider,
                "secrets": secrets}),
            "provider.instance.secrets.set.response",
        )
        .await
}

async fn snapshot_entry(client: &mut Client, id: &str) -> Option<Value> {
    let snapshot = client
        .request(
            json!({"type": "get_providers_snapshot_request"}),
            "get_providers_snapshot_response",
        )
        .await;
    let mut entries = snapshot["entries"].as_array().unwrap().iter();
    entries.find(|entry| entry["provider"] == id).cloned()
}

async fn entry_with(client: &mut Client, id: &str, status: &str) -> Value {
    let mut last = None;
    for _ in 0..100 {
        last = snapshot_entry(client, id).await;
        if let Some(entry) = last.as_ref().filter(|entry| entry["status"] == status) {
            return entry.clone();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{id} did not become {status}: {last:?}");
}

async fn eventually(what: &str, done: impl Fn() -> bool) {
    for _ in 0..100 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_instance_needs_its_secret_launches_with_its_own_settings_and_is_deleted_whole() {
    let (f, log) = fixture();
    let root = f.home.path().to_owned();
    let directory = root.join("providers").join(WORK);
    let secrets_file = root.join("provider-secrets.json");
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;

    let work = json!({
        "extends": BASE, "label": "Example (Work)", "instanceDir": true,
        "instanceSettings": {"region": "us", "apiKey": "never-in-settings"},
        "env": {"FIXTURE_SHARED": "user"},
    });
    configure(&mut client, json!({"providers": {WORK: work}})).await;
    let failed = entry_with(&mut client, WORK, "error").await;
    assert_eq!(
        failed["error"],
        format!("Provider \"{WORK}\" is missing required secrets: apiKey.")
    );
    assert_eq!(failed["label"], "Example (Work)");
    assert_eq!(failed["source"], "custom");
    let settings = &failed["instanceSettings"];
    assert_eq!(settings["values"], json!({"region": "us"}));
    assert_eq!(
        settings["secretStatus"],
        json!({"apiKey": false, "token": false})
    );
    let keys = settings["fields"].as_array().unwrap().iter();
    let keys: Vec<_> = keys.map(|field| field["key"].clone()).collect();
    assert_eq!(keys, ["mode", "region", "apiKey", "token"]);
    // The plugin's own provider needs a key just the same.
    entry_with(&mut client, BASE, "error").await;
    assert_eq!(f.requests("initialize").len(), 0);
    assert!(!directory.exists());

    // Saving the secret never shows it, and the next check launches the instance.
    let saved = set_secrets(
        &mut client,
        WORK,
        json!({"apiKey": "sk-test-secret", "token": "tok-test-secret"}),
    )
    .await;
    assert_eq!(
        (&saved["secretStatus"], &saved["error"], &saved["provider"]),
        (
            &json!({"apiKey": true, "token": true}),
            &json!(null),
            &json!(WORK)
        )
    );
    for (provider, secrets, reason) in [
        (
            "no-such-provider",
            json!({"apiKey": "x"}),
            "no-such-provider",
        ),
        (
            WORK,
            json!({"region": "x"}),
            "no secret fields named: region",
        ),
    ] {
        let refused = set_secrets(&mut client, provider, secrets).await;
        assert_eq!(refused["secretStatus"], Value::Null, "{refused}");
        let error = refused["error"].as_str().unwrap();
        assert!(error.contains(reason), "{error}");
    }
    let ready = entry_with(&mut client, WORK, "ready").await;
    assert_eq!(
        ready["instanceSettings"]["secretStatus"],
        json!({"apiKey": true, "token": true})
    );
    for shown in [&saved, &ready] {
        assert!(!shown.to_string().contains("test-secret"), "{shown}");
    }

    let mode = |path: &PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&directory), 0o700);
    assert_eq!(
        fs::read_to_string(directory.join("prepared")).unwrap(),
        "yes"
    );
    let created = client
        .request(
            json!({"type": "create_agent_request", "config": {
                "provider": WORK, "cwd": f.cwd, "model": "large"}}),
            "status",
        )
        .await;
    assert_eq!(created["status"], "agent_created", "{created}");
    // One launch listed the models, and one runs the agent.
    let opened = f.requests("session/new");
    assert!(opened.len() >= 2, "{opened:?}");
    for opened in opened {
        assert_eq!(opened["argv"], json!(["--stdio", "--home", directory]));
        assert_eq!(
            opened["env"],
            json!({"FIXTURE_ID": WORK, "FIXTURE_DIR": directory, "FIXTURE_REGION": "us",
                "FIXTURE_KEY": "sk-test-secret", "FIXTURE_SHARED": "user"})
        );
        // An instance starts from what the provider it copies has.
        assert_eq!(opened["marker"], "from-config");
    }
    let resolved = calls(&log, "resolve", WORK);
    assert_eq!(resolved.len(), 1, "{resolved:?}");
    assert_eq!(resolved[0]["base"], BASE);
    assert_eq!(resolved[0]["env"], json!({"FIXTURE_SHARED": "user"}));

    // The usage of an agent is read with the login of the copy that runs it.
    let of_agent = json!({"type": "usage.list_reports.request", "forceRefresh": true,
        "agentId": created["agentId"]});
    client
        .request(of_agent, "usage.list_reports.response")
        .await;
    let discovered = calls(&log, "discover", "session");
    assert_eq!(discovered.len(), 1, "{discovered:?}");
    assert_eq!(discovered[0]["key"], "sk-test-secret");
    fs::write(&log, "").unwrap();

    // The usage of each copy is read with its own login.
    set_secrets(&mut client, BASE, json!({"apiKey": "sk-base"})).await;
    let listed = json!({"type": "usage.list_reports.request", "forceRefresh": true});
    client.request(listed, "usage.list_reports.response").await;
    let discovered = calls(&log, "discover", "session");
    let mut keys: Vec<_> = discovered.iter().map(|call| call["key"].as_str()).collect();
    keys.sort();
    assert_eq!(keys, [Some("sk-base"), Some("sk-test-secret")]);
    // A copy without hooks has its own login once it has its own environment.
    assert!(calls(&log, "plain", "session").is_empty());
    let plain = json!({"extends": "plain-acp", "label": "Plain (Work)", "env": {"PLAIN_KEY": "p"}});
    configure(
        &mut client,
        json!({"providers": {"plain-acp": {}, "plain-work": plain}}),
    )
    .await;
    let config: Value =
        serde_json::from_str(&fs::read_to_string(root.join("config.json")).unwrap()).unwrap();
    assert_eq!(config["agents"]["providers"]["plain-acp"], json!({}));
    let listed = json!({"type": "usage.list_reports.request", "forceRefresh": true});
    client.request(listed, "usage.list_reports.response").await;
    assert_eq!(
        calls(&log, "plain", "session"),
        [json!({"plain": "session", "key": "p"})]
    );

    assert_eq!(mode(&secrets_file), 0o600);
    let config = fs::read_to_string(root.join("config.json")).unwrap();
    assert!(!config.contains("test-secret"), "{config}");

    // Deleting it lets the provider clean up, even after the key it needs was cleared.
    let cleared = set_secrets(&mut client, WORK, json!({"apiKey": null})).await;
    assert_eq!(
        cleared["secretStatus"],
        json!({"apiKey": false, "token": true})
    );
    configure(&mut client, json!({"removeProviders": [WORK]})).await;
    eventually("the instance kept its directory", || !directory.exists()).await;
    assert_eq!(
        calls(&log, "cleanup", WORK),
        [
            json!({"cleanup": WORK, "dirExisted": true, "secrets": {"token": "tok-test-secret"},
            "resolved": {}})
        ]
    );
    eventually("the instance kept its secrets", || {
        !fs::read_to_string(&secrets_file).unwrap().contains(WORK)
    })
    .await;
    assert_eq!(snapshot_entry(&mut client, WORK).await, None);

    // The same ID starts with neither secret.
    let again = json!({"extends": BASE, "label": "Example (Work)"});
    configure(&mut client, json!({"providers": {WORK: again}})).await;
    let again = entry_with(&mut client, WORK, "error").await;
    assert_eq!(
        again["instanceSettings"]["secretStatus"],
        json!({"apiKey": false, "token": false})
    );
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_instance_waits_for_its_plugin_and_another_base_gets_none_of_its_secrets() {
    let (f, log) = fixture();
    let root = f.home.path().to_owned();
    let config = root.join("config.json");
    let read = || -> Value { serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap() };
    let mut enabled = read();
    enabled["agents"]["providers"][WORK] = json!({"extends": BASE, "label": "Example (Work)",
        "instanceSettings": {"mode": "login"}, "instanceDir": true});
    let mut disabled = enabled.clone();
    // The daemon has such a provider itself, but not what the plugin's gives an instance.
    disabled["agents"]["providers"]["gravity-work"] = json!({"extends": "antigravity",
        "label": "Antigravity (Work)", "instanceDir": true});
    disabled["agents"]["providers"]["antigravity"] = json!({"instanceDir": true});
    disabled["agents"]["providers"]["goose"] = json!({"instanceDir": true});
    disabled["plugins"]["acp-example"]["enabled"] = json!(false);
    fs::write(&config, disabled.to_string()).unwrap();

    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let offline = entry_with(&mut client, WORK, "error").await;
    assert_eq!(
        offline["error"],
        format!("Custom provider '{WORK}' extends unknown provider '{BASE}'")
    );
    let offline = entry_with(&mut client, "gravity-work", "error").await;
    assert_eq!(
        offline["error"],
        "Custom provider 'gravity-work' extends unknown provider 'antigravity'"
    );
    for own in ["antigravity", "goose"] {
        assert_eq!(snapshot_entry(&mut client, own).await, None);
    }
    drop(client);
    daemon.shutdown().await.unwrap();

    fs::write(&config, enabled.to_string()).unwrap();
    let daemon = start(f.home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    wait_for_plugin(&mut client).await;
    // A field that is not visible is neither required nor shown to the hooks.
    set_secrets(&mut client, WORK, json!({"apiKey": "sk-hidden"})).await;
    entry_with(&mut client, WORK, "ready").await;
    let opened = f.requests("session/new").pop().unwrap();
    assert_eq!(opened["env"]["FIXTURE_KEY"], "");
    let directory = root.join("providers").join(WORK);
    assert!(directory.exists());

    // A file that is refused deletes nothing that it no longer lists or gives another base.
    let moved = json!({WORK: {"extends": "other-acp", "label": "Other (Work)"}});
    for providers in [json!({}), moved] {
        let mut refused = enabled.clone();
        refused["agents"]["providers"] = providers;
        refused["daemon"]["listen"] = json!("not a listener");
        fs::write(&config, refused.to_string()).unwrap();
        let reload = json!({"type": "daemon.config.reload.request"});
        let error = client.request(reload, "rpc_error").await;
        assert!(
            error["error"].as_str().unwrap().contains("daemon.listen"),
            "{error}"
        );
        let refresh = json!({"type": "refresh_providers_snapshot_request"});
        client
            .request(refresh, "refresh_providers_snapshot_response")
            .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(directory.exists());
        let saved = fs::read_to_string(root.join("provider-secrets.json")).unwrap();
        assert!(saved.contains("sk-hidden"));
    }

    // Settings are saved whole, so one that is left out goes back to its default.
    fs::write(&config, enabled.to_string()).unwrap();
    configure(
        &mut client,
        json!({"providers": {WORK: {"instanceSettings": {"region": "us"}}}}),
    )
    .await;
    let saved = read()["agents"]["providers"][WORK].clone();
    assert_eq!(saved["instanceSettings"], json!({"region": "us"}));
    assert_eq!(saved["extends"], BASE);

    // An edit of the file counts once it is reloaded.
    enabled["agents"]["providers"][WORK] = json!({"extends": "codex", "label": "Codex (Work)",
        "enabled": false});
    fs::write(&config, enabled.to_string()).unwrap();
    let reloaded = client
        .request(
            json!({"type": "daemon.config.reload.request"}),
            "daemon.config.reload.response",
        )
        .await;
    assert!(reloaded["appliedPaths"].is_array(), "{reloaded}");
    eventually("the instance kept its directory", || !directory.exists()).await;
    assert_eq!(calls(&log, "cleanup", WORK).len(), 1);
    eventually("the instance kept its secrets", || {
        let saved = fs::read_to_string(root.join("provider-secrets.json")).unwrap();
        !saved.contains("sk-hidden")
    })
    .await;
    drop(client);
    daemon.shutdown().await.unwrap();
}
