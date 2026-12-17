//! The events socket owns both the browser subscription and its in-flight calls.

use crate::browser_automation::SUPPORTED_COMMANDS;
use paseo_client::{
    ClientError, browser_host_register_request, new_request_id, subscription_release_request,
};
use paseo_protocol::{
    BrowserAutomationExecuteRequest, BrowserAutomationExecuteResponsePayload,
    BrowserHostCapability, BrowserHostRegisterResponsePayload, SessionInboundMessage,
};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct BrowserHost {
    pub(super) enabled: bool,
    instance_id: String,
    label: String,
    registering: Option<String>,
    subscription: Option<String>,
    pending: HashSet<String>,
}

impl Default for BrowserHost {
    fn default() -> Self {
        static NEXT_WINDOW: AtomicU64 = AtomicU64::new(1);
        Self::new(&NEXT_WINDOW)
    }
}

impl BrowserHost {
    fn new(next_window: &AtomicU64) -> Self {
        let number = next_window.fetch_add(1, Ordering::Relaxed);
        Self {
            enabled: false,
            instance_id: new_request_id(),
            label: window_label("Paseo desktop", number),
            registering: None,
            subscription: None,
            pending: HashSet::new(),
        }
    }

    pub(super) fn connect(&mut self) -> Option<SessionInboundMessage> {
        // Only the host identity and UI capability survive a reconnect.
        self.pending.clear();
        self.registering = None;
        self.subscription = None;
        self.enabled.then(|| self.register())
    }

    fn register(&mut self) -> SessionInboundMessage {
        let request_id = new_request_id();
        self.registering = Some(request_id.clone());
        browser_host_register_request(
            &request_id,
            BrowserHostCapability {
                host_kind: "desktop app".into(),
                label: Some(self.label.clone()),
                instance_id: Some(self.instance_id.clone()),
                supported_commands: SUPPORTED_COMMANDS.to_vec(),
            },
        )
    }

    pub(super) fn set_enabled(&mut self, enabled: bool) -> Option<SessionInboundMessage> {
        if self.enabled == enabled {
            return None;
        }
        self.enabled = enabled;
        if enabled {
            return self.registering.is_none().then(|| self.register());
        }
        self.pending.clear();
        self.release()
    }

    fn release(&mut self) -> Option<SessionInboundMessage> {
        self.subscription
            .take()
            .map(|id| subscription_release_request(&new_request_id(), &id))
    }

    pub(super) fn registered(
        &mut self,
        payload: BrowserHostRegisterResponsePayload,
    ) -> Option<SessionInboundMessage> {
        if self.registering.as_ref() != Some(&payload.request_id) {
            return None;
        }
        self.registering = None;
        self.subscription = Some(payload.subscription_id);
        if self.enabled { None } else { self.release() }
    }

    pub(super) fn registration_failed(&mut self, error: &ClientError) -> bool {
        if matches!(error, ClientError::Rpc { request_id, .. } | ClientError::InvalidResponse { request_id, .. }
            if self.registering.as_ref() == Some(request_id))
        {
            self.registering = None;
            eprintln!("paseo-desktop: browser host registration failed: {error}");
            return true;
        }
        false
    }

    pub(super) fn accept(&mut self, request: &BrowserAutomationExecuteRequest) -> bool {
        // The broker publishes the host before sending the registration reply.
        self.enabled
            && (self.registering.is_some()
                || (self.subscription.is_some()
                    && (request.subscription_id.is_none()
                        || request.subscription_id == self.subscription)))
            && self.pending.insert(request.request_id.clone())
    }

    pub(super) fn response(
        &mut self,
        payload: BrowserAutomationExecuteResponsePayload,
    ) -> Option<SessionInboundMessage> {
        self.pending.remove(&payload.request_id).then(|| {
            SessionInboundMessage::BrowserAutomationExecuteResponse {
                payload: Box::new(payload),
            }
        })
    }
}

fn window_label(base: &str, number: u64) -> String {
    let suffix = format!(" · Window {number}");
    let mut label: String = base.chars().take(160 - suffix.chars().count()).collect();
    label.push_str(&suffix);
    label
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn registration_and_reconnect() {
        let counter = AtomicU64::new(1);
        let mut host = BrowserHost::new(&counter);
        let mut other = BrowserHost::new(&counter);
        let second = json!(other.set_enabled(true).unwrap());
        assert_eq!(second["label"], "Paseo desktop · Window 2");
        paseo_protocol::UuidString::new(second["instanceId"].as_str().unwrap()).unwrap();
        assert!(host.connect().is_none());
        let first = json!(host.set_enabled(true).unwrap());
        assert!(host.set_enabled(true).is_none());
        let id = first["instanceId"].as_str().unwrap();
        paseo_protocol::UuidString::new(id).unwrap();
        assert_eq!(&id[14..15], "4");
        assert_eq!(
            first,
            json!({
                "type": "browser.host.register.request", "requestId": first["requestId"],
                "hostKind": "desktop app", "label": "Paseo desktop · Window 1", "instanceId": id,
                "supportedCommands": SUPPORTED_COMMANDS,
            })
        );
        assert_ne!(first["instanceId"], second["instanceId"]);
        let next = json!(host.connect().unwrap());
        assert_eq!(first["label"], next["label"]);
        assert_eq!(first["instanceId"], next["instanceId"]);
        assert_ne!(first["requestId"], next["requestId"]);
    }

    #[test]
    fn long_label_preserves_window_number() {
        let label = window_label(&"界".repeat(160), 123);
        assert_eq!(label.chars().count(), 160);
        assert!(label.ends_with(" · Window 123"));
    }

    #[test]
    fn response_is_bound_to_the_requesting_socket() {
        let mut host = BrowserHost::default();
        let registration = host.set_enabled(true).unwrap();
        let request_id = json!(registration)["requestId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            host.registered(BrowserHostRegisterResponsePayload {
                request_id,
                subscription_id: "current".into(),
            })
            .is_none()
        );
        let mut request: BrowserAutomationExecuteRequest = serde_json::from_value(json!({
            "requestId":"call", "subscriptionId":"stale",
            "command":{"command":"list_tabs", "args":{}}
        }))
        .unwrap();
        assert!(!host.accept(&request));
        request.subscription_id = Some("current".into());
        let response = BrowserAutomationExecuteResponsePayload {
            request_id: "call".into(),
            outcome: Ok(json!({"tabs":[]})),
            dialogs: None,
        };
        assert!(host.accept(&request));
        assert_eq!(
            json!(host.response(response.clone()).unwrap()),
            json!({
                "type": "browser.automation.execute.response",
                "payload":{"requestId":"call","ok":true,"result":{"tabs":[]}}
            })
        );
        assert!(host.accept(&request));
        assert!(host.connect().is_some());
        assert!(host.response(response).is_none());
    }
}
