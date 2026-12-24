//! Serde wire types for the protocol-v1 subset used by the native Rust Paseo daemon and CLI.
//!
//! Binary support covers file transfers, host routes, plugin RPC and terminal streams
//! (`binary_frames::terminal`); terminal JSON messages live in [`terminal`]. The crate omits
//! relay messages, password hashing, and the full upstream protocol catalog. Messages outside
//! the implemented subset decode as unknown-variant errors instead of being silently accepted;
//! [`read_ws_outbound_lenient`] returns such daemon frames as [`OutboundRead::Unrecognized`] so a
//! client can log and skip them as upstream's does.

#![forbid(unsafe_code)]

#[macro_use]
mod macros;

pub mod access;
pub mod agent;
pub mod agent_queue;
pub mod authentication;
pub mod binary_frames;
pub mod branch_queries;
pub mod browser;
pub mod frame_transport;
pub mod paseo_worktree;
pub mod project_add;
pub mod project_config;
pub mod workspace_recovery;
pub mod workspace_scripts;
pub mod workspace_setup;

pub mod checkout;
pub mod composer;
pub mod events;
pub mod file_explorer;
pub mod file_transfer;
pub mod forge;
pub mod hosts;
pub mod hub;
pub mod json;
pub mod legacy;
pub mod mcp_server;
pub mod network_tunnel;
pub mod plugin;
pub mod provider;
pub mod schedule;
pub mod session;
pub mod structured_response;
pub mod terminal;
pub mod timeline;
pub mod tunnels;
pub mod usage;
pub mod validated;
pub mod workspace;

pub use access::*;
pub use agent::*;
pub use agent_queue::*;
pub use authentication::*;
pub use branch_queries::*;
pub use browser::*;
pub use paseo_worktree::*;
pub use project_add::*;
pub use project_config::*;
pub use workspace_recovery::*;
pub use workspace_scripts::*;
pub use workspace_setup::*;

pub use checkout::*;
pub use composer::*;
pub use events::*;
pub use file_explorer::*;
pub use file_transfer::*;
pub use forge::*;
pub use hosts::*;
pub use hub::*;
pub use json::{OptionalNullable, RequiredNullable};
pub use legacy::*;
pub use mcp_server::*;
pub use plugin::*;
pub use provider::*;
pub use schedule::*;
pub use session::*;
pub use terminal::*;
pub use timeline::*;
pub use tunnels::*;
pub use usage::*;
pub use validated::*;
pub use workspace::*;
