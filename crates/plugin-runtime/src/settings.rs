//! On-disk storage for host-scoped plugin settings, matching upstream
//! `PluginSettingsStore`: one `<directory>/<settingsId>.json` file holding a
//! `{version, values}` envelope, revisioned by the sha256 of its contents.
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Revision reported when no settings file exists yet.
pub(crate) const MISSING_REVISION: &str = "missing";

pub(crate) fn revision_of(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StoredSettings {
    pub raw: Option<String>,
    pub revision: String,
}

pub(crate) fn read_stored(directory: &Path, id: &str) -> io::Result<StoredSettings> {
    match std::fs::read(directory.join(format!("{id}.json"))) {
        Ok(bytes) => {
            // Upstream reads the file as UTF-8 text and hashes that text.
            let raw = String::from_utf8_lossy(&bytes).into_owned();
            let revision = revision_of(&raw);
            Ok(StoredSettings {
                raw: Some(raw),
                revision,
            })
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(StoredSettings {
            raw: None,
            revision: MISSING_REVISION.to_owned(),
        }),
        Err(error) => Err(error),
    }
}

/// Atomically replaces `<directory>/<id>.json` with `raw` (mode 0600 on Unix)
/// and returns the new revision.
pub(crate) fn persist(directory: &Path, id: &str, raw: &str) -> io::Result<String> {
    static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(directory)?;
    let target = directory.join(format!("{id}.json"));
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let temporary = directory.join(format!(
        "{id}.json.{}-{nonce}-{}.tmp",
        std::process::id(),
        NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed)
    ));
    let result = write_new(&temporary, raw).and_then(|()| std::fs::rename(&temporary, &target));
    let _ = std::fs::remove_file(&temporary);
    result.map(|()| revision_of(raw))
}

fn write_new(path: &Path, raw: &str) -> io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(raw.as_bytes())?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_reports_missing_revision() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            read_stored(&directory.path().join("absent"), "prefs").unwrap(),
            StoredSettings {
                raw: None,
                revision: MISSING_REVISION.to_owned(),
            }
        );
    }

    #[test]
    fn persist_writes_atomically_and_revision_is_sha256() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("plugin-settings").join("example");
        let raw = r#"{"version":1,"values":{"title":"Hi"}}"#;
        assert_eq!(
            revision_of("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let revision = persist(&directory, "prefs", raw).unwrap();
        assert_eq!(revision, revision_of(raw));
        let stored = read_stored(&directory, "prefs").unwrap();
        assert_eq!(stored.raw.as_deref(), Some(raw));
        assert_eq!(stored.revision, revision);
        let entries: Vec<_> = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("prefs.json")]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(directory.join("prefs.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
