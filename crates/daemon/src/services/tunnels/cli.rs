//! Bundled foreground tunnel providers. Status probes are bounded, while each
//! public exposure owns a child process for its entire lifetime.
use std::{
    collections::HashSet,
    io,
    path::Path,
    process::Stdio,
    sync::{Arc, LazyLock},
    time::Duration,
};

use futures_util::future::BoxFuture;
use paseo_core::process::signal_process;
use paseo_protocol::{TunnelAvailability, TunnelStability, TunnelTarget};
use regex::Regex;
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::{Mutex, OwnedMutexGuard, oneshot},
    task::JoinHandle,
    time::timeout,
};

use crate::{
    integrations::{TunnelEvent, TunnelHandle, TunnelProvider, TunnelSink},
    services::process::{CommandOutput, run_bounded},
};

const CLOUDFLARE_DOCS: &str =
    "https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/";
const CLOUDFLARE_INSTALL: &str =
    "https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/";
const FUNNEL_DOCS: &str = "https://tailscale.com/kb/1223/funnel";
const PORTS: [u16; 3] = [443, 8443, 10000];

pub(crate) fn providers() -> Vec<Arc<dyn TunnelProvider>> {
    vec![Arc::new(Cloudflared), Arc::new(Funnel::default())]
}

async fn query(binary: &'static str, args: &'static [&'static str]) -> io::Result<CommandOutput> {
    let result = tokio::task::spawn_blocking(move || {
        run_bounded(
            Path::new(binary),
            args,
            Path::new("."),
            &[],
            None,
            Duration::from_secs(5),
        )
    })
    .await
    .map_err(io::Error::other)??;
    if !result.success {
        return Err(io::Error::other(format!(
            "{binary} {} failed: {}",
            args.join(" "),
            result.stderr.trim()
        )));
    }
    Ok(result)
}

fn missing(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn unavailable(reason: impl Into<String>, install: Option<&str>, hint: &str) -> TunnelAvailability {
    TunnelAvailability::Unavailable {
        reason: reason.into(),
        install_url: install.map(str::to_owned),
        fix_hint: Some(hint.into()),
    }
}

fn cloud_version(stdout: &str, stderr: &str) -> String {
    stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map_or_else(|| "quick tunnel".into(), |v| format!("{v} (quick tunnel)"))
}

fn cloud_url(line: &str) -> Option<String> {
    static QUICK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i-u)https://[a-z0-9-]+\.trycloudflare\.com").unwrap());
    QUICK
        .find_iter(line)
        .map(|m| m.as_str())
        .find(|url| !url.eq_ignore_ascii_case("https://api.trycloudflare.com"))
        .map(str::to_owned)
}

fn target_url(target: &TunnelTarget) -> String {
    let host = &target.host;
    if host.contains(':') && !host.starts_with('[') {
        format!("http://[{host}]:{}", target.port)
    } else {
        format!("http://{host}:{}", target.port)
    }
}

struct Cloudflared;

impl TunnelProvider for Cloudflared {
    fn id(&self) -> &str {
        "cloudflared"
    }
    fn plugin_id(&self) -> &str {
        "cloudflared-tunnel"
    }
    fn label(&self) -> &str {
        "Cloudflare Tunnel"
    }
    fn description(&self) -> Option<&str> {
        Some("Expose local HTTP targets with Cloudflare quick tunnels.")
    }
    fn docs_url(&self) -> Option<&str> {
        Some(CLOUDFLARE_DOCS)
    }

    fn status(&self) -> BoxFuture<'_, Result<TunnelAvailability, String>> {
        Box::pin(async {
            Ok(match query("cloudflared", &["--version"]).await {
                Ok(output) => TunnelAvailability::Available {
                    detail: Some(cloud_version(&output.stdout, &output.stderr)),
                },
                Err(e) if missing(&e) => unavailable(
                    "cloudflared is not installed or not on PATH.",
                    Some(CLOUDFLARE_INSTALL),
                    "Install cloudflared and make sure it is available on PATH.",
                ),
                Err(e) => unavailable(
                    format!("Failed to query cloudflared: {e}"),
                    Some(CLOUDFLARE_INSTALL),
                    "Verify that cloudflared runs cleanly from your shell.",
                ),
            })
        })
    }

    fn open<'a>(
        &'a self,
        _: &'a str,
        target: &'a TunnelTarget,
        sink: TunnelSink,
    ) -> BoxFuture<'a, Result<Box<dyn TunnelHandle>, String>> {
        Box::pin(async move {
            sink(TunnelEvent::Connecting { detail: None });
            let mut command = Command::new("cloudflared");
            command
                .args(["tunnel", "--no-autoupdate", "--url"])
                .arg(target_url(target));
            launch(command, None, sink).map_err(|e| {
                if missing(&e) {
                    "cloudflared is not installed or not on PATH. Install cloudflared and retry."
                        .into()
                } else {
                    e.to_string()
                }
            })
        })
    }
}

fn tailscale_status(raw: &str) -> TunnelAvailability {
    let Ok(status) = serde_json::from_str::<Value>(raw) else {
        return unavailable(
            "Could not parse output from `tailscale status --json`.",
            None,
            "Verify that your Tailscale CLI is up to date.",
        );
    };
    let state = status["BackendState"].as_str().unwrap_or("unknown");
    if state != "Running" {
        return unavailable(
            format!("Tailscale is not connected (state: {state})."),
            None,
            "Run `tailscale up` and sign in to your tailnet.",
        );
    }
    let node = &status["Self"];
    let dns = node["DNSName"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .trim_end_matches('.');
    if dns.is_empty() {
        return unavailable(
            "MagicDNS is not enabled for this Tailscale node.",
            None,
            "Enable MagicDNS in the Tailscale admin console.",
        );
    }
    let funnel = |key: &str| key.to_ascii_lowercase().contains("funnel");
    let enabled = node["Capabilities"]
        .as_array()
        .is_some_and(|caps| caps.iter().filter_map(Value::as_str).any(funnel))
        || node["CapMap"].as_object().is_some_and(|map| {
            map.iter()
                .any(|(k, v)| funnel(k) && !matches!(v, Value::Bool(false) | Value::Null))
        });
    if !enabled {
        return unavailable(
            "Tailscale Funnel is not enabled for this node or tailnet.",
            Some(FUNNEL_DOCS),
            "Enable HTTPS certificates and Funnel in your Tailscale admin console and ACL policy.",
        );
    }
    TunnelAvailability::Available {
        detail: Some(dns.into()),
    }
}

async fn probe() -> TunnelAvailability {
    match query("tailscale", &["status", "--json"]).await {
        Ok(output) => tailscale_status(&output.stdout),
        Err(e) if missing(&e) => unavailable(
            "tailscale CLI is not installed or not on PATH.",
            Some("https://tailscale.com/download"),
            "Install Tailscale and make sure the tailscale CLI is on PATH.",
        ),
        Err(e) => unavailable(
            format!("Tailscale is not running or could not be queried: {e}"),
            None,
            "Start Tailscale and run `tailscale status` to verify connectivity.",
        ),
    }
}

fn occupied_ports(raw: &str) -> Result<HashSet<u16>, String> {
    let mut ports = HashSet::new();
    if raw.trim().is_empty() {
        return Ok(ports);
    }
    let state: Value = serde_json::from_str(raw)
        .map_err(|_| "Could not parse output from `tailscale funnel status --json`.")?;
    for field in ["TCP", "Web", "AllowFunnel"] {
        let Some(map) = state[field].as_object() else {
            continue;
        };
        for (key, value) in map {
            if field == "AllowFunnel"
                && (matches!(value, Value::Null | Value::Bool(false))
                    || value.as_f64() == Some(0.)
                    || value == "")
            {
                continue;
            }
            let port = key.trim().rsplit(':').next().unwrap_or_default();
            if port.bytes().all(|b| b.is_ascii_digit())
                && let Ok(port) = port.parse::<u16>()
            {
                ports.insert(port);
            }
        }
    }
    Ok(ports)
}

// Serialize inspection and allocation. A separate per-port guard follows the
// spawned task so it releases even on launch failure or unexpected exit.
#[derive(Default)]
struct Funnel {
    reservations: Mutex<[Arc<Mutex<()>>; 3]>,
}

struct Reservation {
    port: u16,
    dns: String,
    _guard: OwnedMutexGuard<()>,
}

impl Funnel {
    async fn reserve(&self, dns: String) -> Result<Reservation, String> {
        let slots = self.reservations.lock().await;
        let output = query("tailscale", &["funnel", "status", "--json"])
            .await
            .map_err(|e| {
                format!("Could not read the current Tailscale Funnel configuration: {e}")
            })?;
        let occupied = occupied_ports(&output.stdout)?;
        Self::select_port(&slots, &occupied, dns)
    }

    fn select_port(
        slots: &[Arc<Mutex<()>>; 3],
        occupied: &HashSet<u16>,
        dns: String,
    ) -> Result<Reservation, String> {
        for (port, slot) in PORTS.into_iter().zip(slots.iter()) {
            if !occupied.contains(&port)
                && let Ok(guard) = slot.clone().try_lock_owned()
            {
                return Ok(Reservation {
                    port,
                    dns,
                    _guard: guard,
                });
            }
        }
        Err("All 3 Tailscale Funnel HTTPS ports (443, 8443, 10000) are already in use. Close an existing Funnel exposure before opening another.".into())
    }
}

impl TunnelProvider for Funnel {
    fn id(&self) -> &str {
        "tailscale-funnel"
    }
    fn plugin_id(&self) -> &str {
        self.id()
    }
    fn label(&self) -> &str {
        "Tailscale Funnel"
    }
    fn description(&self) -> Option<&str> {
        Some("Expose local HTTP endpoints on your Tailscale MagicDNS hostname via Funnel.")
    }
    fn docs_url(&self) -> Option<&str> {
        Some(FUNNEL_DOCS)
    }

    fn status(&self) -> BoxFuture<'_, Result<TunnelAvailability, String>> {
        Box::pin(async { Ok(probe().await) })
    }

    fn open<'a>(
        &'a self,
        _: &'a str,
        target: &'a TunnelTarget,
        sink: TunnelSink,
    ) -> BoxFuture<'a, Result<Box<dyn TunnelHandle>, String>> {
        Box::pin(async move {
            sink(TunnelEvent::Connecting { detail: None });
            let dns = match probe().await {
                TunnelAvailability::Unavailable { reason, .. } => return Err(reason),
                TunnelAvailability::Available { detail } => {
                    detail.expect("probe requires MagicDNS")
                }
            };
            let reservation = self.reserve(dns).await?;
            let port = reservation.port;
            let mut command = Command::new("tailscale");
            command
                .arg("funnel")
                .arg(format!("--https={port}"))
                .arg(target_url(target));
            launch(command, Some(reservation), sink)
                .map_err(|e| format!("Failed to start Tailscale Funnel on HTTPS port {port}: {e}"))
        })
    }
}

struct Running {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

struct ProcessHandle(Mutex<Option<Running>>);

impl TunnelHandle for ProcessHandle {
    fn close(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async {
            let mut running = self.0.lock().await;
            if let Some(Running { stop, task }) = running.take() {
                let _ = stop.send(());
                task.await.map_err(|e| e.to_string())?;
            }
            Ok(())
        })
    }
}

fn launch(
    mut command: Command,
    reservation: Option<Reservation>,
    sink: TunnelSink,
) -> io::Result<Box<dyn TunnelHandle>> {
    paseo_core::bounded_command::configure_background_command(command.as_std_mut());
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let (stop, receiver) = oneshot::channel();
    let task = tokio::spawn(monitor(child, reservation, sink, receiver));
    Ok(Box::new(ProcessHandle(Mutex::new(Some(Running {
        stop,
        task,
    })))))
}

fn funnel_url(line: &str, dns: &str, port: u16) -> Option<String> {
    line.to_ascii_lowercase()
        .contains("available on the internet")
        .then(|| {
            if port == 443 {
                format!("https://{dns}")
            } else {
                format!("https://{dns}:{port}")
            }
        })
}

async fn monitor(
    mut child: Child,
    reservation: Option<Reservation>,
    sink: TunnelSink,
    stop: oneshot::Receiver<()>,
) {
    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
    let mut stderr = BufReader::new(child.stderr.take().expect("piped stderr")).lines();
    let mut ready = false;
    let mut last = String::new();
    let drain = async {
        let (mut out, mut err) = (true, true);
        while out || err {
            let line = tokio::select! {
                line = stdout.next_line(), if out => match line { Ok(Some(l)) => l, _ => {out = false; continue;} },
                line = stderr.next_line(), if err => match line { Ok(Some(l)) => l, _ => {err = false; continue;} },
            };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            last.clear();
            last.push_str(line);
            if ready {
                continue;
            }
            let (url, stability) = match &reservation {
                Some(r) => (funnel_url(line, &r.dns, r.port), TunnelStability::Stable),
                None => (cloud_url(line), TunnelStability::Ephemeral),
            };
            if let Some(url) = url {
                ready = true;
                sink(TunnelEvent::Ready {
                    url,
                    stability: Some(stability),
                    detail: None,
                });
            }
        }
    };
    let status = tokio::select! {
        result = async { drain.await; child.wait().await } => result,
        _ = stop => {
            if let Some(pid) = child.id() { let _ = signal_process(pid,false); }
            if timeout(Duration::from_secs(2), child.wait()).await.is_err() {
                let _ = child.kill().await;
            }
            sink(TunnelEvent::Closed { reason: Some("aborted".into()) });
            return;
        }
    };
    let code = status.ok().and_then(|s| s.code());
    if !ready || code != Some(0) {
        let code = code.map_or_else(|| "null".into(), |c| c.to_string());
        let detail = if last.is_empty() {
            String::new()
        } else {
            format!(": {last}")
        };
        let message = match (&reservation, ready) {
            (Some(r), false) => format!(
                "Failed to start Tailscale Funnel on HTTPS port {} (code {code}){detail}",
                r.port
            ),
            (None, false) => {
                format!("cloudflared exited before tunnel became ready (code {code}){detail}")
            }
            (Some(_), true) => format!("tailscale funnel exited with code {code}{detail}"),
            (None, true) => format!("cloudflared exited with code {code}{detail}"),
        };
        sink(TunnelEvent::Error {
            message,
            recoverable: false,
        });
    }
    sink(TunnelEvent::Closed { reason: None });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_brackets_ipv6_once() {
        for host in ["[::1]", "::1"] {
            let target = TunnelTarget {
                host: host.into(),
                port: 8080,
                label: None,
                slug: None,
            };
            assert_eq!(target_url(&target), "http://[::1]:8080");
        }
    }

    #[test]
    fn port_priority_and_reservation_lifetime() {
        let slots = Default::default();
        let occupied = HashSet::from([8443]);
        let reserve = || Funnel::select_port(&slots, &occupied, "node".into());
        let first = reserve().unwrap();
        let second = reserve().unwrap();
        assert_eq!((first.port, second.port), (443, 10000));
        assert!(reserve().is_err());
        drop(first);
        assert_eq!(reserve().unwrap().port, 443);
    }

    #[test]
    fn cloud_output() {
        assert_eq!(
            cloud_version(" \n", "  version x\nother"),
            "version x (quick tunnel)"
        );
        assert_eq!(cloud_version("", ""), "quick tunnel");
        assert_eq!(cloud_url("https://API.trycloudflare.com"), None);
        assert_eq!(cloud_url("https://api.trycloudflare.com | https://Sub-1.trycloudflare.com | https://other.trycloudflare.com").as_deref(), Some("https://Sub-1.trycloudflare.com"));
    }

    #[test]
    fn tailscale_probes() {
        let available = TunnelAvailability::Available {
            detail: Some("node.ts.net".into()),
        };
        assert_eq!(
            tailscale_status(
                r#"{"BackendState":"Running","Self":{"DNSName":" node.ts.net.. ","Capabilities":["https://example.com/Funnel"]}}"#
            ),
            available
        );
        assert_eq!(
            tailscale_status(
                r#"{"BackendState":"Running","Self":{"DNSName":"node.ts.net","CapMap":{"funnel":[]}}}"#
            ),
            available
        );
        for raw in [
            "bad",
            r#"{"BackendState":"Stopped"}"#,
            r#"{"BackendState":"Running","Self":{"Capabilities":["funnel"]}}"#,
            r#"{"BackendState":"Running","Self":{"DNSName":"node.ts.net","CapMap":{"funnel":false}}}"#,
        ] {
            assert!(matches!(
                tailscale_status(raw),
                TunnelAvailability::Unavailable { .. }
            ));
        }
    }

    #[test]
    fn funnel_status_and_readiness() {
        assert!(occupied_ports("invalid").is_err());
        assert!(occupied_ports("  ").unwrap().is_empty());
        assert_eq!(occupied_ports(r#"{"TCP":{"443":{},"invalid":{}},"Web":{"node:8443":{}},"AllowFunnel":{"node:10000":true,"node:101":false}}"#).unwrap(), HashSet::from(PORTS));
        assert_eq!(funnel_url("not ready", "node", 443), None);
        assert_eq!(
            funnel_url("Available on the Internet:", "node", 443).as_deref(),
            Some("https://node")
        );
        assert_eq!(
            funnel_url("available on the internet", "node", 8443).as_deref(),
            Some("https://node:8443")
        );
    }
}
