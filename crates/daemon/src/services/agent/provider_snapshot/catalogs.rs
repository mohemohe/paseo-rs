//! What providers listed, by what they listed it for (upstream `getCatalogCacheKey`). Catalogues
//! that are only read on demand outlive the daemon (upstream `ProviderCatalogCache`).

use super::*;
use paseo_agent::providers::ProviderCatalogData;
use paseo_protocol::{AgentMode, AgentModelDefinition};
use std::sync::{Mutex as StdMutex, MutexGuard};

const VERSION: u64 = 1;
const MAX_SAVED: usize = 64;

/// How recent a catalogue has to be.
#[derive(Clone, Copy)]
pub(in crate::services::agent) struct Need {
    /// When the refresh started that needs it. `None` takes anything that was listed before.
    started: Option<Instant>,
    /// Whether someone asked for the refresh, which also reads on-demand catalogues again.
    force: bool,
}

impl Need {
    pub(in crate::services::agent) fn now() -> Self {
        Self::refresh(Instant::now(), false)
    }

    pub(super) fn known() -> Self {
        Self {
            started: None,
            force: false,
        }
    }

    pub(super) fn refresh(started: Instant, force: bool) -> Self {
        Self {
            started: Some(started),
            force,
        }
    }

    pub(in crate::services::agent) fn force(self) -> bool {
        self.force
    }
}

pub(in crate::services::agent) struct CatalogRequest<'a> {
    pub(in crate::services::agent) home: &'a Path,
    pub(in crate::services::agent) provider: &'a str,
    pub(in crate::services::agent) key: String,
    pub(in crate::services::agent) on_demand: bool,
    pub(in crate::services::agent) executable: Option<&'a Path>,
    pub(in crate::services::agent) need: Need,
}

#[derive(Clone)]
pub(in crate::services::agent) struct ListedCatalog {
    pub(in crate::services::agent) catalog: ProviderCatalogData,
    pub(in crate::services::agent) fetched_at: String,
}

struct Attempt {
    at: Instant,
    fingerprint: Option<String>,
    result: Result<ListedCatalog, String>,
}

type Slot = Arc<Mutex<Option<Attempt>>>;

#[derive(Default)]
pub(in crate::services::agent) struct Catalogs {
    slots: StdMutex<HashMap<String, HashMap<String, Slot>>>,
    /// The plugin process that each provider was last listed by.
    instances: StdMutex<HashMap<String, u64>>,
    file: Mutex<Option<SavedCatalogs>>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct SavedCatalogs {
    version: u64,
    entries: BTreeMap<String, BTreeMap<String, SavedCatalog>>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedCatalog {
    fetched_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binary_fingerprint: Option<String>,
    catalog: SavedModels,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedModels {
    models: Vec<AgentModelDefinition>,
    modes: Vec<AgentMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default_mode_id: Option<String>,
}

impl SavedCatalogs {
    fn read(path: &Path) -> Self {
        let empty = Self {
            version: VERSION,
            entries: BTreeMap::new(),
        };
        let raw = match std::fs::read(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return empty,
            Err(error) => {
                tracing::warn!(%error, "failed to read the saved provider catalogues");
                return empty;
            }
        };
        match serde_json::from_slice::<Self>(&raw) {
            Ok(saved) if saved.version == VERSION => saved,
            Ok(_) => empty,
            Err(error) => {
                tracing::warn!(%error, "ignoring invalid saved provider catalogues");
                empty
            }
        }
    }

    fn prune(&mut self) {
        let mut all: Vec<_> = self
            .entries
            .iter()
            .flat_map(|(provider, saved)| {
                saved.iter().map(move |(key, catalog)| {
                    (catalog.fetched_at.clone(), provider.clone(), key.clone())
                })
            })
            .collect();
        all.sort();
        for (_, provider, key) in all.iter().take(all.len().saturating_sub(MAX_SAVED)) {
            if let Some(saved) = self.entries.get_mut(provider) {
                saved.remove(key);
            }
        }
        self.entries.retain(|_, saved| !saved.is_empty());
    }
}

/// Tells whether the program that listed a catalogue was replaced since.
fn fingerprint(executable: &Path) -> Option<String> {
    let found = std::fs::metadata(executable).ok()?;
    let modified = found.modified().ok()?;
    let modified = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(format!("{}:{}", modified.as_millis(), found.len()))
}

fn same_program(before: Option<&String>, now: Option<&String>) -> bool {
    before.is_none() || now.is_none() || before == now
}

impl Catalogs {
    fn slots(&self) -> MutexGuard<'_, HashMap<String, HashMap<String, Slot>>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lists a catalogue with `discover`, unless a recent enough one is known. Requests for the
    /// same key wait for each other.
    pub(in crate::services::agent) async fn list(
        &self,
        request: CatalogRequest<'_>,
        discover: impl Future<Output = Result<ProviderCatalogData, String>>,
    ) -> Result<ListedCatalog, String> {
        let CatalogRequest {
            home,
            provider,
            key,
            on_demand,
            executable,
            need,
        } = request;
        let key = hash(serde_json::json!(["paseo.provider-catalog/1", key]));
        let slot = self
            .slots()
            .entry(provider.to_owned())
            .or_default()
            .entry(key.clone())
            .or_default()
            .clone();
        let mut last = slot.lock().await;
        let program = executable.and_then(fingerprint);
        if let Some(known) = &*last
            && same_program(known.fingerprint.as_ref(), program.as_ref())
        {
            let after = need.started.map(|started| known.at >= started);
            let enough = match &known.result {
                Ok(_) => after != Some(false) || (on_demand && !need.force),
                // Do not start a failing program again for each workspace.
                Err(_) => after == Some(true),
            };
            if enough {
                return known.result.clone();
            }
        }
        if on_demand
            && !need.force
            && let Some(saved) = self.saved(home, provider, &key).await
            && same_program(saved.binary_fingerprint.as_ref(), program.as_ref())
        {
            let listed = ListedCatalog {
                catalog: ProviderCatalogData {
                    models: saved.catalog.models,
                    modes: saved.catalog.modes,
                    default_mode_id: saved.catalog.default_mode_id,
                    error: None,
                },
                fetched_at: saved.fetched_at,
            };
            *last = Some(Attempt {
                at: Instant::now(),
                fingerprint: program,
                result: Ok(listed.clone()),
            });
            return Ok(listed);
        }
        let result = discover.await.map(|catalog| ListedCatalog {
            catalog,
            fetched_at: iso8601_utc_now(),
        });
        *last = Some(Attempt {
            at: Instant::now(),
            fingerprint: program.clone(),
            result: result.clone(),
        });
        if on_demand
            && let Ok(listed) = &result
            && listed.catalog.error.is_none()
        {
            let saved = SavedCatalog {
                fetched_at: listed.fetched_at.clone(),
                binary_fingerprint: program,
                catalog: SavedModels {
                    models: listed.catalog.models.clone(),
                    modes: listed.catalog.modes.clone(),
                    default_mode_id: listed.catalog.default_mode_id.clone(),
                },
            };
            self.save(home, |file| {
                let own = file.entries.entry(provider.to_owned()).or_default();
                own.insert(key, saved);
                true
            })
            .await;
        }
        result
    }

    async fn saved(&self, home: &Path, provider: &str, key: &str) -> Option<SavedCatalog> {
        let mut file = self.file.lock().await;
        let saved = Self::open(&mut file, home).await;
        saved.entries.get(provider)?.get(key).cloned()
    }

    async fn open<'a>(file: &'a mut Option<SavedCatalogs>, home: &Path) -> &'a mut SavedCatalogs {
        if file.is_none() {
            let path = Self::path(home);
            let read = tokio::task::spawn_blocking(move || SavedCatalogs::read(&path));
            *file = Some(read.await.unwrap_or_default());
        }
        file.get_or_insert_default()
    }

    fn path(home: &Path) -> PathBuf {
        home.join("cache").join("provider-catalogs.json")
    }

    /// `change` returns whether there is something to write.
    async fn save(&self, home: &Path, change: impl FnOnce(&mut SavedCatalogs) -> bool) {
        let mut file = self.file.lock().await;
        let saved = Self::open(&mut file, home).await;
        if !change(saved) {
            return;
        }
        saved.version = VERSION;
        saved.prune();
        let (path, saved) = (Self::path(home), saved.clone());
        let written = tokio::task::spawn_blocking(move || {
            let data = serde_json::to_vec_pretty(&saved)?;
            paseo_core::private_files::write_private_file_atomic(&path, data)
        });
        if let Ok(Err(error)) = written.await {
            tracing::warn!(%error, "failed to save the provider catalogues");
        }
    }

    pub(in crate::services::agent) async fn forget(
        &self,
        home: &Path,
        providers: &BTreeSet<String>,
    ) {
        if providers.is_empty() {
            return;
        }
        self.slots().retain(|id, _| !providers.contains(id));
        self.save(home, |file| {
            let before = file.entries.len();
            file.entries.retain(|id, _| !providers.contains(id));
            file.entries.len() != before
        })
        .await;
    }

    /// Notes which process contributes each provider, and returns the providers whose process was
    /// replaced. Another version of a plugin can list other models under the same key.
    pub(in crate::services::agent) fn replaced<'a>(
        &self,
        current: impl Iterator<Item = (&'a str, u64)>,
    ) -> BTreeSet<String> {
        let mut instances = self
            .instances
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        current
            .filter(|(provider, instance)| {
                instances
                    .insert((*provider).to_owned(), *instance)
                    .is_some_and(|before| before != *instance)
            })
            .map(|(provider, _)| provider.to_owned())
            .collect()
    }
}
