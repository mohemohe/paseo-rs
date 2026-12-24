//! Typing a secret without showing it.
use std::io;
#[cfg(unix)]
use std::process::Command;

/// Shows typed text again when dropped.
pub struct HiddenInput(());

#[cfg(unix)]
impl HiddenInput {
    pub fn start() -> io::Result<Self> {
        // Undoes a change that failed halfway too.
        let hidden = Self(());
        if !Command::new("stty").arg("-echo").status()?.success() {
            return Err(io::Error::other("Cannot disable terminal echo"));
        }
        Ok(hidden)
    }
}

#[cfg(unix)]
impl Drop for HiddenInput {
    fn drop(&mut self) {
        let _ = Command::new("stty").arg("echo").status();
        eprintln!();
    }
}

#[cfg(not(unix))]
impl HiddenInput {
    pub fn start() -> io::Result<Self> {
        Err(io::Error::other(
            "Cannot disable terminal echo on this platform",
        ))
    }
}
