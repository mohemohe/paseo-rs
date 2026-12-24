//! Files Paseo hands to Pi, OMP and OpenCode 2 for one session.

use std::io::Write;
use std::path::{Path, PathBuf};

/// A file only the user can read, because it can carry credentials. It is deleted with the
/// session.
pub(super) struct ExtensionFile {
    dir: PathBuf,
    path: PathBuf,
}

impl ExtensionFile {
    pub(super) fn create(name: &str, text: &str) -> Result<Self, String> {
        let id = super::common::new_id();
        let dir = std::env::temp_dir().join(format!("paseo-extension-{id}"));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        let failed = |error: std::io::Error| format!("Failed to write {name}: {error}");
        builder.create(&dir).map_err(failed)?;
        let file = Self {
            path: dir.join(name),
            dir,
        };
        file.add(name, text)?;
        Ok(file)
    }

    /// Puts another file next to it.
    pub(super) fn add(&self, name: &str, text: &str) -> Result<(), String> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
            .open(self.dir.join(name))
            .and_then(|mut output| output.write_all(text.as_bytes()))
            .map_err(|error| format!("Failed to write {name}: {error}"))
    }

    pub(super) fn directory(&self) -> &Path {
        &self.dir
    }

    pub(super) fn path(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }
}

impl Drop for ExtensionFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
