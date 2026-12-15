//! Best-effort cache for a single daemon. All I/O runs on the panel supervisor.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use paseo_protocol::{PluginCatalogCachedClientBundle, PluginCatalogEntry, PluginId};

use crate::preferences::PreferenceStore;

#[derive(Default)]
pub(crate) struct BundleCache {
    directory: Option<PathBuf>,
    bundles: BTreeMap<PluginId, Bundle>,
}

struct Bundle {
    hash: String,
    raw: String,
}

pub(crate) fn digest(raw: &str) -> String {
    use sha2::{Digest, Sha256};

    format!("{:x}", Sha256::digest(raw.as_bytes()))
}

fn filename(id: &PluginId, hash: &str) -> String {
    // Protocol IDs contain only lowercase ASCII letters, digits and hyphens.
    format!("{id}.{hash}.json")
}

fn parse_filename(name: &str) -> Option<(PluginId, &str)> {
    let (id, hash) = name.strip_suffix(".json")?.rsplit_once('.')?;
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((PluginId::new(id).ok()?, hash))
}

impl BundleCache {
    pub(crate) fn load(home: &Path, server_id: &str) -> Self {
        // Hex keeps opaque server IDs in one path component on case-insensitive volumes.
        let encoded: String = server_id.bytes().map(|b| format!("{b:02x}")).collect();
        let directory = PreferenceStore::cache_dir(home)
            .join("plugin-client-bundles")
            .join(encoded);
        let mut bundles = BTreeMap::new();
        if let Ok(files) = fs::read_dir(&directory) {
            for file in files.flatten() {
                let name = file.file_name();
                let Some((id, hash)) = name.to_str().and_then(parse_filename) else {
                    continue;
                };
                if file.file_type().is_ok_and(|kind| kind.is_file())
                    && let Ok(raw) = fs::read_to_string(file.path())
                    && digest(&raw) == hash
                {
                    bundles.insert(
                        id,
                        Bundle {
                            hash: hash.to_owned(),
                            raw,
                        },
                    );
                }
            }
        }
        Self {
            directory: Some(directory),
            bundles,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.bundles.is_empty()
    }

    pub(crate) fn advertised(&self) -> Vec<PluginCatalogCachedClientBundle> {
        self.bundles
            .iter()
            .map(|(id, bundle)| PluginCatalogCachedClientBundle {
                id: id.clone(),
                client_bundle_hash: bundle.hash.clone(),
            })
            .collect()
    }

    /// Resolve all omissions before publishing or pruning anything. A miss asks the
    /// caller for one fresh catalog without any advertised hashes.
    pub(crate) fn reconcile(&mut self, catalog: &mut [PluginCatalogEntry]) -> bool {
        for entry in catalog
            .iter_mut()
            .filter(|entry| entry.client_bundle.is_none())
        {
            let Some(bundle) = self
                .bundles
                .get(&entry.id)
                .filter(|b| entry.client_bundle_hash.as_ref() == Some(&b.hash))
            else {
                return false;
            };
            entry.client_bundle = Some(bundle.raw.clone());
        }

        let mut retained = BTreeMap::new();
        for entry in catalog {
            let (Some(hash), Some(raw)) = (&entry.client_bundle_hash, &entry.client_bundle) else {
                continue; // Older daemons send complete bundles without hashes.
            };
            if let Some(bundle) = self.bundles.remove(&entry.id).filter(|b| &b.hash == hash) {
                retained.insert(entry.id.clone(), bundle);
                continue;
            }
            if digest(raw) != *hash {
                continue;
            }
            if let Some(directory) = &self.directory {
                let _ =
                    paseo_core::write_file_atomic(&directory.join(filename(&entry.id, hash)), raw);
            }
            retained.insert(
                entry.id.clone(),
                Bundle {
                    hash: hash.clone(),
                    raw: raw.clone(),
                },
            );
        }
        self.bundles = retained;
        if let Some(directory) = &self.directory
            && let Ok(files) = fs::read_dir(directory)
        {
            for file in files.flatten() {
                if let Some((id, hash)) = file.file_name().to_str().and_then(parse_filename)
                    && self
                        .bundles
                        .get(&id)
                        .is_none_or(|bundle| bundle.hash != hash)
                {
                    let _ = fs::remove_file(file.path());
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_matches_sha256_vectors() {
        assert_eq!(
            digest("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            digest("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            digest(&"a".repeat(1_000_000)),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    fn entry(raw: &str) -> PluginCatalogEntry {
        PluginCatalogEntry {
            id: PluginId::new("test-plugin").unwrap(),
            client_bundle: Some(raw.into()),
            client_bundle_hash: Some(digest(raw)),
            requirements: None,
        }
    }

    #[test]
    fn reload_merge_replace_and_prune_are_scoped_to_server() {
        let temp = tempfile::tempdir().unwrap();
        let load = |server| BundleCache::load(temp.path(), server);
        let original = entry("original ✓");
        assert!(load("../one").reconcile(&mut [original.clone()]));
        assert!(load("../ONE").is_empty());
        assert!(load("../ONE").reconcile(&mut [entry("")]));
        let mut cache = load("../one");
        assert_eq!(
            cache.advertised()[0].client_bundle_hash,
            digest("original ✓")
        );
        let mut omitted = [original.clone()];
        omitted[0].client_bundle = None;
        assert!(cache.reconcile(&mut omitted));
        assert_eq!(omitted, [original]);
        assert!(cache.reconcile(&mut [entry("replacement")]));
        let directory = cache.directory.as_ref().unwrap();
        assert!(directory.starts_with(temp.path()));
        assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
        assert_eq!(
            load("../one").advertised()[0].client_bundle_hash,
            digest("replacement")
        );
        assert!(cache.reconcile(&mut []));
        assert!(load("../one").is_empty());
        assert!(!load("../ONE").is_empty());
    }

    #[test]
    fn corruption_is_a_miss_and_failed_reconciliation_does_not_prune() {
        let temp = tempfile::tempdir().unwrap();
        let load = || BundleCache::load(temp.path(), "server");
        let mut cache = load();
        let mut catalog = [entry("fresh")];
        assert!(cache.reconcile(&mut catalog));
        let path = cache
            .directory
            .unwrap()
            .join(filename(&catalog[0].id, &digest("fresh")));
        fs::write(&path, "corrupt").unwrap();
        let mut cache = load();
        assert!(cache.advertised().is_empty());
        catalog[0].client_bundle = None;
        assert!(!cache.reconcile(&mut catalog));
        assert!(path.exists());
        assert!(cache.reconcile(&mut [entry("fresh")]));
        assert_eq!(fs::read_to_string(path).unwrap(), "fresh");
        assert!(load().reconcile(&mut catalog));
        assert_eq!(catalog[0].client_bundle.as_deref(), Some("fresh"));
    }
}
