use crate::services::password::TunnelGrant;
use paseo_protocol::{DaemonPermission, NetworkTunnelCreateTicketResponsePayload};
use std::{collections::HashMap, sync::Arc};

#[derive(Debug)]
pub(crate) struct Identity {
    pub grant: Arc<TunnelGrant>,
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
    ) -> Result<NetworkTunnelCreateTicketResponsePayload, getrandom::Error> {
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes)?;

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
        Ok(NetworkTunnelCreateTicketResponsePayload {
            request_id,
            ticket,
            expires_at_ms,
        })
    }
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
    use crate::services::{access::Principal, clients::Key, password::AuthMethod};
    fn issue(store: &mut TicketStore, now: i64) -> String {
        let response = store
            .issue(
                "id".into(),
                Identity {
                    grant: Arc::new(TunnelGrant::new(
                        Key::new(AuthMethod::Unprotected, "client", &Principal::owner(None)),
                        AuthMethod::Unprotected,
                        false,
                    )),
                    permissions: vec![DaemonPermission::WorkspaceWrite],
                    session_id: 7,
                },
                now,
            )
            .unwrap();
        assert_eq!(response.expires_at_ms, now + 30_000);
        response.ticket
    }
    #[test]
    fn distinct_url_safe_tickets_encode_32_bytes() {
        let mut store = TicketStore::default();
        let first = issue(&mut store, 1);
        let second = issue(&mut store, 1);
        assert_ne!(first, second);
        for ticket in [first, second] {
            assert_eq!(ticket.len(), 43);
            const ALPHABET: &[u8] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let mut decoded = Vec::new();
            let mut buffer = 0u16;
            let mut bits = 0;
            for byte in ticket.bytes() {
                let digit = ALPHABET.iter().position(|&ch| ch == byte).unwrap();
                buffer = (buffer << 6) | digit as u16;
                bits += 6;
                if bits >= 8 {
                    bits -= 8;
                    decoded.push((buffer >> bits) as u8);
                }
            }
            assert_eq!(decoded.len(), 32);
            assert_eq!(buffer & 3, 0); // Two unused bits in the last digit.
        }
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
