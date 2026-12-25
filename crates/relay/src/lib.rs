//! Daemon sessions over an untrusted relay (upstream `packages/relay`, `connection-offer` and
//! the relay parts of `daemon-endpoints`).
//!
//! The daemon and its clients both dial out to the relay, which only forwards their messages.
//! [`Socket`] secures what it forwards from one end to the other: a Noise NK handshake with the
//! key of the daemon, which the client got with the [`Offer`], and authenticated records.
//! Upstream's older construction without replay protection is not supported.
#![forbid(unsafe_code)]

mod dial;
mod keys;
mod noise;
mod offer;
mod proxy;
mod settings;
mod socket;

pub use dial::{DialError, Io, WebSocket, connect_pipe, dial, dial_request, reach};
pub use keys::DaemonKeyPair;
pub use offer::{DEFAULT_RELAY_ENDPOINT, Offer, Relay, daemon_url, relay_endpoint};
pub use settings::{Overrides, Settings, saved_enabled, terminal_qr};
pub use socket::{HandshakeError, Socket};
