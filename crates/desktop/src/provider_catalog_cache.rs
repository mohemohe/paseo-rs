//! The preference store is memory-backed, with atomic persistence in live sessions.
use crate::composer::ProviderCatalog;
use crate::preferences::PreferenceStore;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    server: String,
    pub cwd: Option<String>,
}

pub(crate) fn normalize(path: Option<&str>) -> Option<String> {
    let path = path.filter(|path| !path.trim().is_empty())?;
    // Paths belong to the server, which may run a different OS.
    let windows = path.replace('\\', "/");
    let windows = windows.strip_prefix("//?/").unwrap_or(&windows);
    if windows.as_bytes().get(1..3) == Some(b":/") && windows.as_bytes()[0].is_ascii_alphabetic() {
        return Some(format!(
            "{}:/{}",
            windows[..1].to_ascii_uppercase(),
            windows[3..].trim_end_matches('/')
        ));
    }
    if let Some(unc) = windows
        .strip_prefix("UNC/")
        .filter(|_| path.starts_with(r"\\?\") || path.starts_with("//?/"))
    {
        return Some(format!("//{}", unc.trim_end_matches('/')));
    }
    let path = if windows.starts_with("//") {
        windows
    } else {
        path
    };
    let trimmed = path.trim_end_matches('/');
    Some(if trimmed.is_empty() { "/" } else { trimmed }.to_owned())
}

#[derive(serde::Deserialize)]
pub(crate) struct Entry {
    pub hash: Option<String>,
    pub catalog: ProviderCatalog,
}

impl Key {
    pub fn new(server: &str, cwd: Option<&str>) -> Self {
        Self {
            server: server.into(),
            cwd: normalize(cwd),
        }
    }

    fn storage_key(&self) -> String {
        format!(
            "provider-catalog-v1:{}",
            serde_json::json!([self.server, self.cwd])
        )
    }

    pub fn read(&self, prefs: &PreferenceStore) -> Option<Entry> {
        serde_json::from_value(prefs.get(&self.storage_key())?.clone()).ok()
    }

    pub fn write(
        &self,
        prefs: &mut PreferenceStore,
        hash: &Option<String>,
        catalog: &ProviderCatalog,
    ) {
        let key = self.storage_key();
        let value = serde_json::json!({"hash":hash, "catalog":catalog});
        if prefs.get(&key) != Some(&value) {
            prefs.set(&key, value);
        }
    }

    pub fn invalidate(&self, prefs: &mut PreferenceStore) {
        prefs.remove(&self.storage_key());
    }
}
