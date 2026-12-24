//! A provider's account signs in from its settings, through a plugin in its real process.
use crate::{offline_daemon, plugin_panel::counter_plugin};
use paseo_desktop::{
    bridge::{self, BridgeOptions},
    state::{SettingsSection, State},
    test_support as support, view,
};
use rune::{Env, Key, KeyEvent, Runtime};
use serde_json::json;
use std::{
    fs,
    sync::Arc,
    time::{Duration, Instant},
};

const PLUGIN: &str = r#"
import { z } from "zod";
export default function contribute(server) {
  let login;
  server.registerAuthenticationSource({
    id: "example",
    label: "Example account",
    credential: { id: "example.key.v1", schema: z.object({ key: z.string() }) },
    methods: [{ id: "browser", label: "Browser" }, { id: "key", label: "Key" }],
    async status() {
      return login ? { status: "connected", accountLabel: "Ada" } : { status: "sign_in_required", reason: "missing" };
    },
    async acquire() {
      return login ? { status: "available", value: login } : { status: "sign_in_required", reason: "missing" };
    },
    async authenticate(method, flow) {
      const key = await flow.requestInput({ message: `Local ${flow.isLocalClient}, ${method}`, actions: [], input: { label: "Key", secret: true } });
      await flow.commit(async () => { login = { key }; });
    },
    async disconnect() { login = undefined; },
  });
  server.registerProvider({
    id: "example-ai", label: "Example AI",
    authentication: { sourceId: "example", credentialType: "example.key.v1" },
    async connect() {
      let listener;
      return {
        version: 1, capabilities: [],
        async send({ type, requestId }) {
          if (type !== "catalog") return;
          const id = login ? "signed-in" : "signed-out";
          listener({ type: "catalog", requestId, catalog: { models: [{ id, label: id }], modes: [] } });
        },
        onEvent(added) { listener = added; return () => {}; },
        async close() {},
      };
    },
  });
  return () => {};
}
"#;

fn wait(rt: &mut Runtime<State>, start: Instant, what: &str, ready: impl Fn(&[String]) -> bool) {
    let deadline = Instant::now() + counter_plugin::TEST_TIMEOUT;
    loop {
        rt.update(|state, tx| {
            support::poll(state, start.elapsed().as_secs_f64(), tx);
        });
        rt.frame(1.0 / 60.0);
        let texts: Vec<_> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        if ready(&texts) {
            return;
        }
        assert!(Instant::now() < deadline, "{what}: {texts:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_text(rt: &mut Runtime<State>, start: Instant, text: &str) {
    wait(rt, start, text, |texts| texts.iter().any(|own| own == text));
}

/// Clicks once the button takes it.
fn click(rt: &mut Runtime<State>, start: Instant, key: &str) {
    let deadline = Instant::now() + counter_plugin::TEST_TIMEOUT;
    let ready = |rt: &Runtime<State>| {
        rt.elements()
            .iter()
            .any(|e| e.key.as_deref() == Some(key) && e.focusable)
    };
    while !ready(rt) {
        assert!(Instant::now() < deadline, "{key}");
        wait(rt, start, key, |_| true);
        std::thread::sleep(Duration::from_millis(10));
    }
    rt.click(key);
}

#[test]
fn a_provider_signs_in_and_disconnects_in_its_settings() {
    let home = tempfile::tempdir().unwrap();
    // Keeps the CLIs installed on this machine out of it.
    let off = [
        "claude",
        "codex",
        "copilot",
        "opencode",
        "pi",
        "antigravity",
    ]
    .map(|id| (id.to_owned(), json!({"enabled": false})));
    let providers: serde_json::Map<_, _> = off.into_iter().collect();
    let config = json!({
        "version": 1, "pluginsEnabled": true, "agents": {"providers": providers},
    });
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let root = tempfile::tempdir().unwrap();
    let id = "local-example";
    let plugin = root.path().join(id);
    fs::create_dir(&plugin).unwrap();
    let manifest = json!({"id": id, "requirements": {"paseo": ">=0.22.0"}});
    fs::write(plugin.join("paseo-plugin.json"), manifest.to_string()).unwrap();
    fs::write(plugin.join("index.server.ts"), PLUGIN).unwrap();
    let executor = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let path = plugin.to_str().unwrap();
    let (daemon, _, _, server) =
        executor.block_on(counter_plugin::start_counter_daemon(&home, path));
    let mut state = State::default();
    support::enter_live_mode(&mut state);
    let handle = bridge::spawn(
        BridgeOptions {
            daemon_launcher: offline_daemon::launcher(),
            usage_reports: false,
            ..BridgeOptions::for_home(home.path(), false)
        },
        Arc::new(|| {}),
    )
    .unwrap();
    support::attach_bridge(&mut state, handle.commands.clone(), handle.events);
    let mut rt = Runtime::new(state, view, (1280.0, 1400.0), Env::new(true, 1.0));
    let start = Instant::now();
    while support::host_id(&rt.state) != Some(server.as_str()) {
        wait(&mut rt, start, "the host", |_| true);
    }
    rt.update(|s, _| {
        support::open_settings(s);
        support::select_settings_section(s, SettingsSection::Providers);
    });
    click(&mut rt, start, "settings-provider-example-ai");
    wait_text(&mut rt, start, "Example account");
    wait_text(&mut rt, start, "サインアウト済み");
    wait_text(&mut rt, start, "signed-out");
    click(&mut rt, start, "provider-sign-in-method");
    click(&mut rt, start, "provider-sign-in-method-key");
    click(&mut rt, start, "provider-sign-in");
    wait_text(&mut rt, start, "Local true, key");

    // Leaving the page does not end the sign-in.
    rt.update(|s, _| support::select_settings_section(s, SettingsSection::General));
    wait(&mut rt, start, "another page", |texts| {
        texts.iter().all(|text| text != "Local true, key")
    });
    rt.update(|s, _| support::select_settings_section(s, SettingsSection::Providers));
    wait_text(&mut rt, start, "Local true, key");
    rt.click("provider-sign-in-answer");
    rt.key(KeyEvent::from(Key::Text("K".to_owned())));
    click(&mut rt, start, "provider-sign-in-submit");
    wait_text(&mut rt, start, "接続済み · Ada");
    wait_text(&mut rt, start, "サインインが完了しました");
    wait_text(&mut rt, start, "signed-in");

    click(&mut rt, start, "provider-disconnect");
    click(&mut rt, start, "provider-account-confirm");
    wait_text(&mut rt, start, "サインアウト済み");
    wait_text(&mut rt, start, "signed-out");
    handle
        .commands
        .send(bridge::BridgeCommand::Shutdown)
        .unwrap();
    handle
        .done
        .recv_timeout(counter_plugin::TEST_TIMEOUT)
        .unwrap();
    executor.block_on(counter_plugin::shutdown_daemon(daemon));
}
