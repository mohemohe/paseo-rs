//! In-memory provider registry and exposure lifetimes.
pub(crate) mod cli;
mod session;

use crate::integrations::{TunnelEvent, TunnelProvider};
use crate::router::iso8601_utc_now;
use futures_util::future::join_all;
use paseo_protocol::{
    DaemonPermission, TunnelAvailability, TunnelExposure,
    TunnelExposureOpenRequestPayload as Request, TunnelProviderInfo, TunnelState, TunnelTarget,
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::http::Uri;

type Listener = Arc<dyn Fn(&TunnelExposure) + Send + Sync>;
/// How to stop an exposure, and what tells when it is ready.
type Opening = (watch::Sender<bool>, oneshot::Receiver<OpenResult>);
type OpenResult = Result<TunnelExposure, TunnelError>;

#[derive(Debug)]
pub(crate) struct TunnelError {
    code: &'static str,
    pub(crate) message: String,
}
impl TunnelError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    fn aborted() -> Self {
        Self::new("aborted", "Tunnel exposure request was aborted")
    }
}

struct Entry {
    snapshot: TunnelExposure,
    stop: watch::Sender<bool>,
}

#[derive(Default)]
struct State {
    providers: BTreeMap<String, Arc<dyn TunnelProvider>>,
    active: HashMap<String, Entry>,
    observers: HashMap<String, mpsc::UnboundedSender<TunnelExposure>>,
    listener_check: super::network_tunnel::ListenerCheck,
    listener: Option<Listener>,
    shutdown: bool,
    #[cfg(test)]
    resolve_delay: Option<Duration>,
}

impl State {
    fn list(&self) -> Vec<TunnelExposure> {
        let mut snapshots: Vec<_> = self.active.values().map(|e| e.snapshot.clone()).collect();
        snapshots.sort_by(|a, b| (&a.created_at, &a.id).cmp(&(&b.created_at, &b.id)));
        snapshots
    }
}

#[derive(Clone, Default)]
pub(crate) struct TunnelService(Arc<Mutex<State>>);

fn valid_host(host: &str) -> bool {
    if host.len() > 253 {
        return false;
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip.parse::<std::net::Ipv6Addr>().is_ok();
    }
    host.parse::<std::net::IpAddr>().is_ok()
        || host
            .strip_suffix('.')
            .unwrap_or(host)
            .split('.')
            .all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
}

fn http_url(url: &str) -> bool {
    url.parse::<Uri>().is_ok_and(|u| {
        matches!(u.scheme_str(), Some("http" | "https"))
            && u.host().is_some_and(|h| !h.is_empty())
            && u.authority().is_some_and(|a| {
                let host_port = a.as_str().rsplit('@').next().unwrap_or_default();
                host_port == a.host() || a.port_u16().is_some()
            })
    })
}

impl TunnelService {
    pub(super) fn set_listener_check(&self, check: super::network_tunnel::ListenerCheck) {
        self.0.lock().unwrap().listener_check = check;
    }

    #[cfg(test)]
    fn set_test_resolve_delay(&self, delay: Option<Duration>) {
        self.0.lock().unwrap().resolve_delay = delay;
    }

    pub(crate) fn configure(&self, providers: Vec<Arc<dyn TunnelProvider>>, listener: Listener) {
        let mut state = self.0.lock().unwrap();
        state.listener = Some(listener);
        for provider in providers {
            let id = provider.id().trim().to_owned();
            if id.is_empty() || state.providers.contains_key(&id) {
                tracing::warn!(%id,"Ignoring empty or duplicate tunnel provider ID");
                continue;
            }
            state.providers.insert(id, provider);
        }
    }
    async fn providers(&self) -> Vec<TunnelProviderInfo> {
        let providers: Vec<_> = self.0.lock().unwrap().providers.values().cloned().collect();
        join_all(providers.into_iter().map(|p| async move {
            let availability =
                p.status()
                    .await
                    .unwrap_or_else(|reason| TunnelAvailability::Unavailable {
                        reason,
                        install_url: None,
                        fix_hint: None,
                    });
            TunnelProviderInfo {
                id: p.id().into(),
                plugin_id: p.plugin_id().into(),
                label: p.label().into(),
                description: p.description().map(str::to_owned),
                docs_url: p.docs_url().map(str::to_owned),
                availability,
            }
        }))
        .await
    }
    pub(crate) fn list(&self) -> Vec<TunnelExposure> {
        self.0.lock().unwrap().list()
    }
    pub(crate) fn get(&self, id: &str) -> Option<TunnelExposure> {
        self.0
            .lock()
            .unwrap()
            .active
            .get(id)
            .map(|e| e.snapshot.clone())
    }

    fn publish(&self, snapshot: &TunnelExposure) {
        let listener = {
            let mut state = self.0.lock().unwrap();
            if snapshot.state == TunnelState::Closed {
                state.active.remove(&snapshot.id);
            } else if let Some(entry) = state.active.get_mut(&snapshot.id) {
                entry.snapshot = snapshot.clone();
            }
            state
                .observers
                .retain(|_, tx| tx.send(snapshot.clone()).is_ok());
            state.listener.clone()
        };
        if let Some(listener) = listener {
            listener(snapshot)
        }
    }

    /// Every change of every exposure from now on. `key` names the observer.
    pub(super) fn subscribe(&self, key: &str) -> mpsc::UnboundedReceiver<TunnelExposure> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.0.lock().unwrap().observers.insert(key.to_owned(), tx);
        rx
    }

    pub(crate) async fn close(&self, id: &str) -> bool {
        let stop = self
            .0
            .lock()
            .unwrap()
            .active
            .get(id)
            .map(|e| e.stop.clone());
        let Some(stop) = stop else { return false };
        stop.send_replace(true);
        stop.closed().await;
        true
    }

    pub(crate) async fn shutdown(&self) {
        self.0.lock().unwrap().shutdown = true;
        join_all(self.list().iter().map(|e| self.close(&e.id))).await;
    }

    pub(crate) async fn open(&self, input: Request) -> OpenResult {
        self.open_checked(input, None).await
    }
    pub(crate) async fn open_for(
        &self,
        input: Request,
        permissions: &[DaemonPermission],
    ) -> OpenResult {
        self.open_checked(input, Some(permissions)).await
    }
    async fn open_checked(
        &self,
        input: Request,
        permissions: Option<&[DaemonPermission]>,
    ) -> OpenResult {
        self.open_with_timeout(input, Duration::from_secs(30), permissions)
            .await
    }
    async fn open_with_timeout(
        &self,
        input: Request,
        timeout: Duration,
        permissions: Option<&[DaemonPermission]>,
    ) -> OpenResult {
        let deadline = tokio::time::Instant::now() + timeout;
        let provider_id = input.provider_id.trim().to_owned();
        let provider = self.provider(&provider_id)?;
        let host = input.host.trim();
        if !valid_host(host) {
            return Err(TunnelError::new(
                "invalid_target",
                format!(
                    "Tunnel target host must be a valid hostname or IP address (got \"{}\")",
                    input.host
                ),
            ));
        }
        if input.port == 0 {
            return Err(TunnelError::new(
                "invalid_target",
                "Tunnel target port must be an integer between 1 and 65535 (got 0)",
            ));
        }
        let mut target_host = host.to_owned();
        if let Some(permissions) = permissions {
            let (check, test_delay) = {
                let state = self.0.lock().unwrap();
                let check = state.listener_check.clone();
                #[cfg(test)]
                let delay = state.resolve_delay;
                #[cfg(not(test))]
                let delay: Option<Duration> = None;
                (check, delay)
            };
            if test_delay.is_some() || check.exposes_privilege(permissions) {
                let resolution = tokio::time::timeout_at(deadline, async {
                    if let Some(delay) = test_delay {
                        tokio::time::sleep(delay).await;
                    }
                    check.resolve(host, input.port).await
                })
                .await
                .map_err(|_| {
                    TunnelError::new("open_timeout", "Timed out resolving tunnel target")
                })?;
                // `timeout_at` polls the inner future before the deadline, so a
                // resolution that finishes at or after the deadline would still
                // be adopted; reject it explicitly.
                if tokio::time::Instant::now() >= deadline {
                    return Err(TunnelError::new(
                        "open_timeout",
                        "Timed out resolving tunnel target",
                    ));
                }
                let resolution = resolution.map_err(|_| {
                    TunnelError::new("invalid_target", "Could not resolve tunnel target")
                })?;
                match resolution {
                    super::network_tunnel::TargetResolution::DaemonListener => {
                        return Err(TunnelError::new(
                            "invalid_target",
                            "Tunnel target must not be the daemon's own listener",
                        ));
                    }
                    super::network_tunnel::TargetResolution::Resolved(ip) => {
                        target_host = ip.to_string();
                    }
                    super::network_tunnel::TargetResolution::Literal => {}
                }
            }
        }
        let (stop, ready) = self.begin(provider, input, target_host)?.1;
        let mut guard = Pending(Some(stop.clone()));
        let result = tokio::time::timeout_at(deadline, ready).await;
        guard.0 = None;
        match result {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(TunnelError::new(
                "tunnel_error",
                "Tunnel provider stopped unexpectedly",
            )),
            Err(_) => {
                stop.send_replace(true);
                Err(TunnelError::new(
                    "open_timeout",
                    format!(
                        "Timed out waiting for tunnel provider \"{provider_id}\" to become ready"
                    ),
                ))
            }
        }
    }

    fn provider(&self, id: &str) -> Result<Arc<dyn TunnelProvider>, TunnelError> {
        let state = self.0.lock().unwrap();
        state.providers.get(id).cloned().ok_or_else(|| {
            TunnelError::new(
                "provider_not_found",
                format!("Unknown tunnel provider: {id}"),
            )
        })
    }

    /// Opens a tunnel to the daemon's own target without waiting for it to be ready.
    pub(super) fn expose(&self, input: Request) -> OpenResult {
        let provider = self.provider(input.provider_id.trim())?;
        let host = input.host.clone();
        Ok(self.begin(provider, input, host)?.0)
    }

    /// The new exposure, how to stop it, and what tells when it is ready.
    fn begin(
        &self,
        provider: Arc<dyn TunnelProvider>,
        input: Request,
        target_host: String,
    ) -> Result<(TunnelExposure, Opening), TunnelError> {
        let id = input.id.map_or_else(
            || format!("tun_{}", uuid::Uuid::new_v4()),
            |id| id.trim().to_owned(),
        );
        if id.is_empty() {
            return Err(TunnelError::new(
                "invalid_target",
                "Tunnel exposure ID must not be empty",
            ));
        }
        let now = iso8601_utc_now();
        let snapshot = TunnelExposure {
            id: id.clone(),
            provider_id: provider.id().trim().to_owned(),
            target: TunnelTarget {
                host: target_host,
                port: input.port,
                label: input.label,
                slug: input.slug,
            },
            state: TunnelState::Connecting,
            url: None.into(),
            stability: None.into(),
            detail: None.into(),
            error: None.into(),
            created_at: now.clone(),
            updated_at: now,
        };
        let (stop, rx) = watch::channel(false);
        {
            let mut state = self.0.lock().unwrap();
            if state.shutdown {
                return Err(TunnelError::aborted());
            }
            if state.active.contains_key(&id) {
                return Err(TunnelError::new(
                    "exposure_duplicate",
                    format!("Tunnel exposure \"{id}\" is already active"),
                ));
            }
            state.active.insert(
                id,
                Entry {
                    snapshot: snapshot.clone(),
                    stop: stop.clone(),
                },
            );
        }
        self.publish(&snapshot);
        let (tx, ready) = oneshot::channel();
        tokio::spawn(self.clone().run(provider, snapshot.clone(), rx, tx));
        Ok((snapshot, (stop, ready)))
    }

    // One task owns each handle. All close callers wait on the same receiver's lifetime.
    async fn run(
        self,
        provider: Arc<dyn TunnelProvider>,
        mut snapshot: TunnelExposure,
        mut stop: watch::Receiver<bool>,
        ready: oneshot::Sender<OpenResult>,
    ) {
        let mut pending = Some(ready);
        let (tx, mut events) = mpsc::unbounded_channel();
        let sink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let handle = tokio::select! {
            _ = stop.changed() => None,
            result = provider.open(&snapshot.id, &snapshot.target, sink) => match result {
                Ok(handle) => Some(handle),
                Err(message) => {
                    snapshot.error = Some(message).into();
                    None
                }
            }
        };
        if let Some(handle) = handle {
            loop {
                let event = tokio::select! {
                    _ = stop.changed() => break,
                    Some(event) = events.recv() => event,
                };
                match event {
                    TunnelEvent::Connecting { detail } => {
                        if snapshot.state == TunnelState::Connecting && snapshot.detail.0 == detail
                        {
                            continue;
                        }
                        snapshot.state = TunnelState::Connecting;
                        snapshot.detail = detail.into();
                    }
                    TunnelEvent::Ready {
                        url,
                        stability,
                        detail,
                    } => {
                        if !http_url(&url) {
                            snapshot.error = Some(format!(
                                "Tunnel provider \"{}\" reported invalid URL: {url}",
                                snapshot.provider_id
                            ))
                            .into();
                            break;
                        }
                        snapshot.state = TunnelState::Ready;
                        snapshot.url = Some(url).into();
                        snapshot.stability = stability.into();
                        snapshot.detail = detail.into();
                        snapshot.error = None.into();
                    }
                    TunnelEvent::Reconnecting { reason } => {
                        snapshot.state = TunnelState::Reconnecting;
                        snapshot.detail = reason.into();
                    }
                    TunnelEvent::Error {
                        message,
                        recoverable,
                    } => {
                        snapshot.state = TunnelState::Error;
                        snapshot.error = Some(message.clone()).into();
                        if !recoverable && let Some(tx) = pending.take() {
                            snapshot.updated_at = iso8601_utc_now();
                            self.publish(&snapshot);
                            let _ = tx.send(Err(TunnelError::new("open_failed", message)));
                            continue;
                        }
                    }
                    TunnelEvent::Closed { reason } => {
                        if reason.is_some() {
                            snapshot.detail = reason.into()
                        }
                        break;
                    }
                }
                snapshot.updated_at = iso8601_utc_now();
                self.publish(&snapshot);
                if snapshot.state == TunnelState::Ready
                    && let Some(tx) = pending.take()
                {
                    let _ = tx.send(Ok(snapshot.clone()));
                }
            }
            if let Err(error) = handle.close().await {
                tracing::warn!(%error, "Tunnel handle close failed");
            }
        }
        snapshot.state = TunnelState::Closed;
        snapshot.updated_at = iso8601_utc_now();
        self.publish(&snapshot);
        if let Some(tx) = pending {
            let _ = tx.send(Err(TunnelError::new(
                "open_failed",
                snapshot
                    .error
                    .0
                    .unwrap_or_else(|| "Tunnel closed before becoming ready".into()),
            )));
        }
    }
}

// Dropping an in-flight request also cancels the provider.
struct Pending(Option<watch::Sender<bool>>);
impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(stop) = self.0.take() {
            stop.send_replace(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::FakeTunnelProvider;

    fn setup(events: Vec<TunnelEvent>) -> (TunnelService, Arc<FakeTunnelProvider>, Request) {
        let service = TunnelService::default();
        let fake = Arc::new(FakeTunnelProvider::new(
            "test",
            TunnelAvailability::Available { detail: None },
            events,
        ));
        service.configure(vec![fake.clone()], Arc::new(|_| {}));
        let request = Request {
            request_id: "req".into(),
            provider_id: "test".into(),
            id: None,
            host: "[::1]".into(),
            port: 8080,
            label: None,
            slug: None,
        };
        (service, fake, request)
    }

    #[test]
    fn validate_hosts_and_urls() {
        for h in ["localhost", "foo-bar.example.", "127.0.0.1", "::1", "[::1]"] {
            assert!(valid_host(h), "{h}")
        }
        for h in [
            "",
            "[127.0.0.1]",
            "bad:80",
            "a..b",
            "-bad",
            "bad-",
            "a/b",
            &"a".repeat(64),
        ] {
            assert!(!valid_host(h), "{h}")
        }
        for url in [
            "https://demo.example",
            "http://[::1]:80/path",
            "https://host:8443",
        ] {
            assert!(http_url(url), "{url}")
        }
        for url in [
            "https://",
            "file:///path",
            "ftp://demo.example",
            "https://localhost:70000",
        ] {
            assert!(!http_url(url), "{url}")
        }
    }

    #[tokio::test]
    async fn timeout_closes_handle() {
        let (service, fake, request) = setup(vec![]);
        let err = service
            .open_with_timeout(request, Duration::from_millis(25), None)
            .await
            .unwrap_err();
        assert_eq!(err.code, "open_timeout");
        service.shutdown().await;
        assert!(service.list().is_empty());
        assert_eq!(fake.closes().len(), 1);
    }

    #[tokio::test]
    async fn slow_resolution_times_out_with_open_timeout() {
        let (service, fake, request) = setup(vec![TunnelEvent::Ready {
            url: "https://demo.example".into(),
            stability: None,
            detail: None,
        }]);
        service.set_test_resolve_delay(Some(Duration::from_secs(5)));
        let err = service
            .open_with_timeout(
                request,
                Duration::from_millis(25),
                Some(&[DaemonPermission::TunnelManage]),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, "open_timeout");
        assert_eq!(err.message, "Timed out resolving tunnel target");
        assert!(service.list().is_empty());
        assert!(fake.opens().is_empty());
    }

    #[tokio::test]
    async fn resolution_completing_at_deadline_times_out() {
        let (service, fake, request) = setup(vec![TunnelEvent::Ready {
            url: "https://demo.example".into(),
            stability: None,
            detail: None,
        }]);
        service.set_test_resolve_delay(Some(Duration::from_millis(5)));
        // Stall this single-threaded runtime past the deadline so the
        // resolution future is ready when the runtime next polls the timeout,
        // which `timeout_at` observes as the inner future winning the race.
        tokio::spawn(async {
            std::thread::sleep(Duration::from_millis(150));
        });
        let err = service
            .open_with_timeout(
                request,
                Duration::from_millis(50),
                Some(&[DaemonPermission::TunnelManage]),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, "open_timeout");
        assert_eq!(err.message, "Timed out resolving tunnel target");
        assert!(service.list().is_empty());
        assert!(fake.opens().is_empty());
    }

    #[tokio::test]
    async fn first_ready_survives_reconnect_and_shared_close() {
        let (service, fake, request) = setup(vec![
            TunnelEvent::Error {
                message: "retry".into(),
                recoverable: true,
            },
            TunnelEvent::Ready {
                url: "https://demo.example".into(),
                stability: None,
                detail: None,
            },
            TunnelEvent::Reconnecting {
                reason: Some("retrying".into()),
            },
        ]);
        let ready = service.open(request).await.unwrap();
        assert!(ready.id.starts_with("tun_"));
        assert!(ready.error.is_null());
        assert_eq!(ready.state, TunnelState::Ready);
        let current = service.get(&ready.id).unwrap();
        assert_eq!(current.state, TunnelState::Reconnecting);
        assert_eq!(current.url, ready.url);
        assert_eq!(
            tokio::join!(service.close(&ready.id), service.close(&ready.id)),
            (true, true)
        );
        assert_eq!(fake.closes(), [ready.id]);
    }

    #[tokio::test]
    async fn invalid_ready_removes_exposure() {
        let (service, fake, request) = setup(vec![TunnelEvent::Ready {
            url: "file:///tmp".into(),
            stability: None,
            detail: None,
        }]);
        let err = service.open(request).await.unwrap_err();
        assert_eq!(err.code, "open_failed");
        assert!(service.list().is_empty());
        assert_eq!(fake.closes().len(), 1);
    }
}
