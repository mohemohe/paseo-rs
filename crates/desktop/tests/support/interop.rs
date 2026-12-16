//! Shared isolation checks for the CLI, bridge and live desktop interop suites.
use std::path::PathBuf;

#[path = "upstream.rs"]
mod upstream;
pub use upstream::{cleanup, scratch, upstream};

#[path = "fake_claude.rs"]
mod fake_claude;

pub fn fake_claude_path() -> Option<PathBuf> {
    fake_claude::find().ok()
}
