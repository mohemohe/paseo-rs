//! Boa host settings follow upstream PluginSettingsStore: a `{version, values}`
//! envelope in `<directory>/<settingsId>.json` with a sha256 revision.
use crate::refinements::start_with_settings;
use crate::runtime::compile_source;
use paseo_plugin_runtime::{PluginHostEvent, PluginRuntime};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::{Arc, Mutex};

const DISPLAY_SETTINGS: &str = r#"
import { z } from "zod";
import { defineSettings } from "@getpaseo/plugin";
export default server => {
  server.registerSettings(defineSettings({
    id: "display", scope: "host", version: 2,
    schema: z.object({ title: z.string().default("Agent monitor") }),
    migrate: async (values, from) => ({ title: `${values.name} (v${from})` }),
  }));
  return () => {};
};
"#;

fn revision(raw: &str) -> String {
    Sha256::digest(raw.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn changed_events(runtime: &PluginRuntime) -> Arc<Mutex<Vec<String>>> {
    let changed = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&changed);
    runtime
        .set_daemon_sink(Arc::new(move |event| {
            if let PluginHostEvent::SettingsChanged { settings_id } = event {
                sink.lock().unwrap().push(settings_id.clone());
            }
        }))
        .unwrap();
    changed
}

fn invoke(runtime: &PluginRuntime, method: &str, input: Value) -> Value {
    runtime.invoke(method, input).unwrap().unwrap()
}

fn stored(directory: &Path) -> String {
    std::fs::read_to_string(directory.join("display.json")).unwrap()
}

#[test]
fn boa_settings_persist_across_restarts_and_report_changes() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("plugin-settings").join("local-example");
    let runtime = start_with_settings(DISPLAY_SETTINGS, &directory);
    let changed = changed_events(&runtime);

    let read = invoke(&runtime, "settings.display.read", json!({}));
    assert_eq!(
        read,
        json!({"status": "ready", "revision": "missing", "values": {"title": "Agent monitor"}})
    );
    let saved = invoke(
        &runtime,
        "settings.display.write",
        json!({"revision": "missing", "values": {"title": "Mine"}}),
    );
    let raw = stored(&directory);
    assert_eq!(
        serde_json::from_str::<Value>(&raw).unwrap(),
        json!({"version": 2, "values": {"title": "Mine"}})
    );
    assert_eq!(
        saved,
        json!({"status": "saved", "revision": revision(&raw), "values": {"title": "Mine"}})
    );
    let conflict = invoke(
        &runtime,
        "settings.display.write",
        json!({"revision": "missing", "values": {"title": "Stale"}}),
    );
    assert_eq!(conflict["status"], "conflict");
    assert_eq!(*changed.lock().unwrap(), vec!["display".to_owned()]);
    runtime.shutdown().unwrap();

    // A new runtime (daemon restart, disable/enable, update) reads the file.
    let runtime = start_with_settings(DISPLAY_SETTINGS, &directory);
    let changed = changed_events(&runtime);
    let read = invoke(&runtime, "settings.display.read", json!({}));
    assert_eq!(
        read,
        json!({"status": "ready", "revision": revision(&raw), "values": {"title": "Mine"}})
    );
    let reset = invoke(
        &runtime,
        "settings.display.reset",
        json!({"revision": revision(&raw)}),
    );
    let raw = stored(&directory);
    assert_eq!(
        reset,
        json!({"status": "saved", "revision": revision(&raw), "values": {"title": "Agent monitor"}})
    );
    assert_eq!(*changed.lock().unwrap(), vec!["display".to_owned()]);
    runtime.shutdown().unwrap();
}

#[test]
fn boa_settings_migrate_older_versions_and_report_invalid_values() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("local-example");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("display.json"),
        r#"{"version":1,"values":{"name":"Old"}}"#,
    )
    .unwrap();
    let runtime = start_with_settings(DISPLAY_SETTINGS, &directory);
    let changed = changed_events(&runtime);
    let read = invoke(&runtime, "settings.display.read", json!({}));
    let raw = stored(&directory);
    assert_eq!(
        serde_json::from_str::<Value>(&raw).unwrap(),
        json!({"version": 2, "values": {"title": "Old (v1)"}})
    );
    assert_eq!(
        read,
        json!({"status": "ready", "revision": revision(&raw), "values": {"title": "Old (v1)"}})
    );
    assert_eq!(*changed.lock().unwrap(), vec!["display".to_owned()]);

    std::fs::write(directory.join("display.json"), r#"{"version":3,"values":{}}"#).unwrap();
    let read = invoke(&runtime, "settings.display.read", json!({}));
    assert_eq!(read["status"], "invalid");
    assert_eq!(read["error"], "Settings were saved by a newer plugin version");
    runtime.shutdown().unwrap();

    let required = start_with_settings(
        r#"
import { z } from "zod";
import { defineSettings } from "@getpaseo/plugin";
export default server => {
  server.registerSettings(defineSettings({
    id: "token", scope: "host", version: 1, schema: z.object({ token: z.string() }),
  }));
  return () => {};
};
"#,
        &directory,
    );
    let read = invoke(&required, "settings.token.read", json!({}));
    assert_eq!(read["status"], "invalid");
    assert_eq!(read["revision"], "missing");
    required.shutdown().unwrap();
}

#[test]
fn boa_settings_require_a_storage_directory() {
    let Err(error) = PluginRuntime::start(&compile_source(DISPLAY_SETTINGS)) else {
        panic!("registerSettings without storage must fail");
    };
    assert!(
        error
            .to_string()
            .contains("Plugin settings storage is unavailable"),
        "{error}"
    );
}
