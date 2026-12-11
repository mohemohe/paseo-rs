//! Serde wire types for the protocol-v1 subset used by the native Rust Paseo daemon and CLI.
//!
//! The crate models serialized JSON wire semantics rather than daemon behavior. It deliberately
//! omits binary plugin/terminal frames, relay messages, password hashing, and the full upstream
//! protocol catalog. Messages outside the implemented subset decode as unknown-variant errors
//! instead of being silently accepted.

#![forbid(unsafe_code)]

pub mod agent;
pub mod json;
pub mod plugin;
pub mod session;
pub mod validated;
pub mod workspace;

pub use agent::*;
pub use json::{OptionalNullable, RequiredNullable};
pub use plugin::*;
pub use session::*;
pub use validated::*;
pub use workspace::*;
