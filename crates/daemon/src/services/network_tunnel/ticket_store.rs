use paseo_protocol::{DaemonPermission, NetworkTunnelCreateTicketResponsePayload};
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Debug)]
#[allow(dead_code)] // Consumed by the future tunnel handshake.
pub(crate) struct Identity {
    pub principal_id: String,
    pub permissions: Vec<DaemonPermission>,
    pub session_id: u64,
}
struct Entry {
    identity: Identity,
    expires: i64,
    order: u64,
}

#[derive(Default)]
pub(crate) struct TicketStore {
    entries: HashMap<String, Entry>,
    sequence: u64,
}

impl TicketStore {
    pub(crate) fn issue(
        &mut self,
        request_id: String,
        identity: Identity,
        now: i64,
    ) -> NetworkTunnelCreateTicketResponsePayload {
        self.entries.retain(|_, entry| entry.expires > now);
        if self.entries.len() >= 1024 {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.order)
                .unwrap()
                .0
                .clone();
            self.entries.remove(&oldest);
        }
        let bytes = [Uuid::new_v4().into_bytes(), Uuid::new_v4().into_bytes()].concat();
        let ticket = super::super::upload::base64_encode(&bytes)
            .trim_end_matches('=')
            .replace('+', "-")
            .replace('/', "_");
        let expires_at_ms = now + 30_000;
        self.sequence += 1;
        self.entries.insert(
            ticket.clone(),
            Entry {
                identity,
                expires: expires_at_ms,
                order: self.sequence,
            },
        );
        NetworkTunnelCreateTicketResponsePayload {
            request_id,
            ticket,
            expires_at_ms,
        }
    }
    #[allow(dead_code)]
    pub(crate) fn redeem(&mut self, ticket: &str, now: i64) -> Option<Identity> {
        self.entries
            .remove(ticket)
            .filter(|e| now < e.expires)
            .map(|e| e.identity)
    }
    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn issue(store: &mut TicketStore, now: i64) -> String {
        let response = store.issue(
            "id".into(),
            Identity {
                principal_id: "owner".into(),
                permissions: vec![DaemonPermission::WorkspaceWrite],
                session_id: 7,
            },
            now,
        );
        assert_eq!(response.expires_at_ms, now + 30_000);
        response.ticket
    }
    #[test]
    fn single_use_and_deadline() {
        let mut store = TicketStore::default();
        let key = issue(&mut store, 10);
        assert_eq!(store.redeem(&key, 30009).unwrap().session_id, 7);
        assert!(store.redeem(&key, 11).is_none());
        let key = issue(&mut store, 10);
        assert!(store.redeem(&key, 30010).is_none());
        assert!(store.redeem(&key, 10).is_none());
    }
    #[test]
    fn oldest_evicted_even_with_equal_times() {
        let mut store = TicketStore::default();
        let oldest = issue(&mut store, 1);
        let second = issue(&mut store, 1);
        for _ in 0..1023 {
            issue(&mut store, 1);
        }
        assert!(store.redeem(&oldest, 1).is_none());
        assert!(store.redeem(&second, 1).is_some());
        issue(&mut store, 30001);
        assert_eq!(store.entries.len(), 1);
    }
}
