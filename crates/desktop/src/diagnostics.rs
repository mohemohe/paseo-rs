//! Help dialogs and the per-server projection of the desktop bridge.
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::time::Duration;

use paseo_protocol::session::ActivityLogPayload;

use crate::bridge::BridgeCommand;
use crate::i18n::{Lang, tr, trf};
use crate::preferences::{HOST_LABELS_KEY, PreferenceStore};
use crate::state::{ConnectionStatus, ServerInfoView, State};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Dialog {
    Shortcuts,
    Diagnostics,
}

#[derive(Default)]
pub(crate) struct Support {
    pub(crate) dialog: Option<Dialog>,
    pub(crate) home: PathBuf,
    hosts: BTreeMap<String, Host>,
    sequence: u64,
}

#[derive(Default)]
struct Host {
    info: ServerInfoView,
    online: bool,
    activity: VecDeque<ActivityLogPayload>,
    probe: Option<Probe>,
}

struct Probe {
    id: String,
    latency: Option<Result<Duration, String>>,
    report: Option<Result<String, String>>,
}

pub(crate) const REQUEST_PREFIX: &str = "desktop-diagnostics-";
const UNSUPPORTED: &str = "このホストではサポートされていません";
const OFFLINE: &str = "オフライン";

impl Support {
    pub(crate) fn connected(&mut self, info: &ServerInfoView) {
        let host = self.hosts.entry(info.server_id.clone()).or_default();
        host.info = info.clone();
        host.online = true;
    }

    // The current bridge drops its one transport as a unit. Keep the history
    // across reconnects, but never accept replies from the previous connection.
    pub(crate) fn disconnected(&mut self) {
        for host in self.hosts.values_mut() {
            host.online = false;
            host.probe = None;
        }
    }

    pub(crate) fn activity(&mut self, server: &str, entry: ActivityLogPayload) {
        let log = &mut self.hosts.entry(server.to_owned()).or_default().activity;
        if log.iter().any(|existing| existing.id == entry.id) {
            return;
        }
        if log.len() == 200 {
            log.pop_front();
        }
        log.push_back(entry);
    }

    fn pending(&mut self, server: &str, id: &str) -> Option<&mut Probe> {
        self.hosts
            .get_mut(server)?
            .probe
            .as_mut()
            .filter(|p| p.id == id)
    }

    pub(crate) fn latency(&mut self, server: &str, id: &str, result: Result<Duration, String>) {
        if let Some(p) = self.pending(server, id) {
            p.latency.get_or_insert(result);
        }
    }

    pub(crate) fn report(&mut self, server: &str, id: &str, result: Result<String, String>) {
        if let Some(p) = self.pending(server, id) {
            p.report.get_or_insert(result);
        }
    }
}

pub(crate) fn close(state: &mut State) {
    state.support.dialog = None;
    for host in state.support.hosts.values_mut() {
        host.probe = None;
    }
}

pub(crate) fn open_shortcuts(state: &mut State) {
    state.support.dialog = Some(Dialog::Shortcuts);
}

pub(crate) fn collect(state: &mut State) {
    let lang = state.settings.lang();
    state.support.dialog = Some(Dialog::Diagnostics);
    let support = &mut state.support;
    for (server_id, host) in &mut support.hosts {
        if !host.online {
            continue;
        }
        support.sequence += 1;
        let id = format!("{REQUEST_PREFIX}{}", support.sequence);
        let supported = host.info.features.contains("daemonDiagnostics");
        let sent = state.bridge_commands.as_ref().is_some_and(|commands| {
            commands
                .send(BridgeCommand::CollectDiagnostics {
                    server_id: server_id.clone(),
                    request_id: id.clone(),
                    supported,
                })
                .is_ok()
        });
        host.probe = Some(Probe {
            id,
            latency: (!sent).then(|| Err(tr(lang, OFFLINE).into())),
            report: if supported {
                (!sent).then(|| Err(tr(lang, OFFLINE).into()))
            } else {
                Some(Err(tr(lang, UNSUPPORTED).into()))
            },
        });
    }
}

fn label(state: &State, id: &str, info: &ServerInfoView) -> String {
    state
        .prefs
        .get(HOST_LABELS_KEY)
        .and_then(|labels| labels.get(id))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(info.hostname.as_deref().filter(|s| !s.trim().is_empty()))
        .unwrap_or(id)
        .to_owned()
}

fn version(lang: Lang, info: &ServerInfoView) -> String {
    info.version.as_deref().map_or_else(
        || tr(lang, "不明").into(),
        |v| format!("v{}", v.trim_start_matches('v')),
    )
}

pub(crate) fn host_versions(state: &State) -> Vec<String> {
    let lang = state.settings.lang();
    if state.support.hosts.is_empty() {
        if let Some(info) = &state.server_info {
            let status = if state.is_connected() {
                version(lang, info)
            } else {
                tr(lang, OFFLINE).into()
            };
            return vec![format!("{}  {status}", label(state, &info.server_id, info))];
        }
        return vec![format!("{}  {}", tr(lang, "ローカル"), tr(lang, OFFLINE))];
    }
    state
        .support
        .hosts
        .iter()
        .map(|(id, host)| {
            let status = if host.online {
                version(lang, &host.info)
            } else {
                tr(lang, OFFLINE).into()
            };
            format!("{}  {status}", label(state, id, &host.info))
        })
        .collect()
}

// Use the same redacted sections for the screen and the clipboard.
pub(crate) fn sections(state: &State) -> Vec<(String, String)> {
    let lang = state.settings.lang();
    let home = &state.support.home;
    let storage = PreferenceStore::default_path(home);
    let mut sections = vec![(
        tr(lang, "アプリ").into(),
        format!(
            "Paseo v{}\nOS: {}/{}\nPASEO_HOME: {}\n{}: {}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            home.display(),
            tr(lang, "ストレージ"),
            storage.display()
        ),
    )];
    if state.support.hosts.is_empty() {
        let status = match state.connection {
            ConnectionStatus::Connecting { .. } => "接続中",
            ConnectionStatus::Connected { .. } => "接続済み (server_info 待ち)",
            ConnectionStatus::Disconnected { .. } => OFFLINE,
        };
        sections.push((tr(lang, "ローカル").into(), tr(lang, status).into()));
    }
    for (id, host) in &state.support.hosts {
        let name = label(state, id, &host.info);
        let status = if host.online { "接続済み" } else { OFFLINE };
        let mut body = trf(
            lang,
            "{0} · デーモン {1}",
            &[tr(lang, status), &version(lang, &host.info)],
        );
        if let Some(p) = &host.probe {
            let latency = match &p.latency {
                Some(Ok(d)) => format!("{:.1} ms", d.as_secs_f64() * 1000.0),
                Some(Err(e)) => e.clone(),
                None => tr(lang, "測定中…").into(),
            };
            let report = match &p.report {
                Some(Ok(s) | Err(s)) => s.as_str(),
                None => "収集中…",
            };
            body.push_str(&trf(
                lang,
                "\n往復時間: {0}\n診断結果: {1}",
                &[&latency, report],
            ));
        }
        sections.push((name.clone(), body));
        let mut entries = Vec::new();
        for entry in host.activity.iter().rev() {
            let kind = serde_json::to_value(entry.kind).unwrap_or_default();
            entries.push(format!(
                "{}  {}  {}",
                entry.timestamp,
                kind.as_str().unwrap_or("?"),
                entry.content
            ));
        }
        sections.push((
            trf(lang, "最近のデーモンアクティビティ · {0}", &[&name]),
            if entries.is_empty() {
                tr(lang, "なし").into()
            } else {
                entries.join("\n")
            },
        ));
    }
    for (heading, body) in &mut sections {
        *heading = redact(state, heading);
        *body = redact(state, body);
    }
    sections
}

pub(crate) fn report_text(state: &State) -> String {
    sections(state)
        .into_iter()
        .map(|(title, body)| format!("{title}\n{body}"))
        .collect::<Vec<_>>()
        .join("\n\n")
}

// Logs are free-form (including quoted JSON and authorization headers). Drop
// the remainder of a sensitive line rather than guessing where a value ends.
fn redact(state: &State, input: &str) -> String {
    let mut text = input.to_owned();
    if let ConnectionStatus::Connected { endpoint } | ConnectionStatus::Connecting { endpoint } =
        &state.connection
        && !endpoint.is_empty()
    {
        text = text.replace(endpoint, "[redacted]");
    }
    text.lines()
        .map(|line| {
            let lower = line.to_ascii_lowercase();
            let markers = [
                "paseo://",
                "bearer ",
                "basic ",
                "sk-",
                "ghp_",
                "github_pat_",
                "ws://",
                "wss://",
                "http://",
                "https://",
            ];
            let direct = markers.iter().filter_map(|&m| lower.find(m)).min();
            let keys = [
                "password",
                "token",
                "secret",
                "authorization",
                "apikey",
                "api_key",
                "api-key",
                "daemonpublickeyb64",
                "relaykey",
                "publickey",
                "?key",
                "&key",
                "cookie",
                "passwd",
                "private_key",
                "privatekey",
            ];
            let field = keys
                .iter()
                .filter_map(|&key| {
                    lower.match_indices(key).find_map(|(i, _)| {
                        let rest =
                            lower[i + key.len()..].trim_start_matches(['"', '\'', ' ', '\t']);
                        rest.starts_with([':', '=']).then_some(i)
                    })
                })
                .min();
            match direct.into_iter().chain(field).min() {
                Some(i) => format!("{}[redacted]", &line[..i]),
                None => line.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn info(id: &str, supported: bool) -> ServerInfoView {
        let mut info = ServerInfoView {
            server_id: id.into(),
            hostname: Some(format!("host-{id}")),
            version: Some("1.2.3".into()),
            ..Default::default()
        };
        if supported {
            info.features.insert("daemonDiagnostics".into());
        }
        info
    }

    #[test]
    fn retries_and_close_invalidate_both_results() {
        let mut state = State::default();
        let (tx, rx) = mpsc::channel();
        state.bridge_commands = Some(tx);
        state.support.connected(&info("a", true));
        let request = |state: &mut State| {
            collect(state);
            let BridgeCommand::CollectDiagnostics {
                server_id,
                request_id,
                supported,
            } = rx.try_recv().unwrap()
            else {
                panic!("missing diagnostics command");
            };
            assert!(supported);
            assert_eq!(server_id, "a");
            request_id
        };
        let first = request(&mut state);
        let second = request(&mut state);
        assert_ne!(first, second);
        state.support.report("a", &first, Ok("stale".into()));
        state.support.report("b", &second, Ok("wrong".into()));
        state
            .support
            .latency("a", &first, Ok(Duration::from_secs(1)));
        state.support.latency("a", &second, Err("timed out".into()));
        state.support.report(
            "a",
            &second,
            Ok("current\nAuthorization: Bearer abc".into()),
        );
        state.support.report("a", &second, Ok("duplicate".into()));
        let text = report_text(&state);
        assert!(text.contains("current") && text.contains("timed out"));
        for hidden in ["abc", "stale", "wrong", "duplicate"] {
            assert!(!text.contains(hidden));
        }
        close(&mut state);
        state.support.report("a", &second, Ok("late".into()));
        assert!(state.support.pending("a", &second).is_none());
    }

    #[test]
    fn older_host_still_measures_latency_and_offline_host_keeps_its_label() {
        let mut state = State::default();
        state.support.home = PathBuf::from("/test/home");
        state.support.connected(&info("a", true));
        state.support.disconnected();
        state.support.connected(&info("b", false));
        state
            .prefs
            .set(HOST_LABELS_KEY, serde_json::json!({"a":"Office"}));
        assert_eq!(
            host_versions(&state),
            ["Office  オフライン", "host-b  v1.2.3"]
        );
        let (tx, rx) = mpsc::channel();
        state.bridge_commands = Some(tx);
        collect(&mut state);
        let BridgeCommand::CollectDiagnostics {
            server_id,
            request_id,
            supported: false,
        } = rx.try_recv().unwrap()
        else {
            panic!("expected ping only");
        };
        assert_eq!(server_id, "b");
        assert!(rx.try_recv().is_err());
        state
            .support
            .latency("b", &request_id, Ok(Duration::from_millis(17)));
        state
            .support
            .report("b", &request_id, Ok("unexpected".into()));
        let text = report_text(&state);
        for value in [
            UNSUPPORTED,
            "17.0 ms",
            "Paseo v",
            "storage.json",
            "PASEO_HOME",
            std::env::consts::ARCH,
        ] {
            assert!(text.contains(value), "{value}");
        }
        assert!(!text.contains("unexpected"));
    }

    #[test]
    fn activity_is_bounded_per_host_and_shown_newest_first() {
        let mut state = State::default();
        for id in ["a", "b"] {
            state.support.connected(&info(id, true));
            for n in (0..201).chain([1]) {
                let entry = serde_json::from_value(serde_json::json!({
                    "id": n.to_string(), "timestamp": "2026-12-01T00:00:00Z",
                    "type":"tool_call", "content": format!("{id}-{n} token=hidden")
                }))
                .unwrap();
                state.support.activity(id, entry);
            }
            let log = &state.support.hosts[id].activity;
            assert_eq!(log.len(), 200);
            assert_eq!(log.front().unwrap().id, "1");
        }
        let text = report_text(&state);
        assert!(text.contains("2026-12-01T00:00:00Z  tool_call  b-200"));
        assert!(text.find("a-200").unwrap() < text.find("a-199").unwrap());
        assert!(!text.contains("hidden"));
    }

    #[test]
    fn english_report_preserves_host_text_and_redacts_secrets() {
        let mut state = State::default();
        state.settings.language = "en".into();
        assert_eq!(host_versions(&state), ["Local  Offline"]);
        state.support.connected(&info("a", true));
        let (tx, _rx) = mpsc::channel();
        state.bridge_commands = Some(tx);
        collect(&mut state);
        let id = state.support.hosts["a"].probe.as_ref().unwrap().id.clone();
        state
            .support
            .report("a", &id, Ok("不明 {0} token=hidden".into()));
        let report = report_text(&state);
        assert!(report.contains("Connected · Daemon v1.2.3"));
        assert!(report.contains("Round-trip time: Measuring…"));
        assert!(report.contains("Diagnostic report: 不明 {0} [redacted]"));
        assert!(!report.contains("hidden"));
    }

    #[test]
    fn secrets_are_removed_from_free_form_text() {
        let state = State::default();
        for line in [
            "paseo://pair/private",
            "https://host/?key=private",
            "api_key = 'private value'",
            r#"{"password": "private"}"#,
            "daemonPublicKeyB64: private",
            "relayKey=private",
            "Authorization: Bearer private",
            "🐾 accessToken=private",
        ] {
            assert!(!redact(&state, line).contains("private"));
        }
        assert_eq!(redact(&state, "safe\nログ"), "safe\nログ");
    }
}
