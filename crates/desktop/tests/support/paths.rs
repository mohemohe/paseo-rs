//! Runtime paths for desktop fixtures and snapshots.
use std::path::PathBuf;

/// Returns the desktop library directory beside the application package.
pub fn manifest_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Run this test through Cargo"))
        .parent()
        .expect("desktop app has a workspace crates directory")
        .join("desktop")
}
