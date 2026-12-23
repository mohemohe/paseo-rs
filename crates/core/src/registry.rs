use crate::atomic_file::{
    AtomicFileOperations, AtomicPublication, SystemAtomicFileOperations,
    write_file_atomic_with_publication_check,
};
use crate::paths::{are_equivalent_paths, last_path_segment, normalize_path_for_identity};
use crate::storage_json::{RequiredNullable, optional_nonnull};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

pub mod workspace_labels;

pub type JsonObject = Map<String, Value>;

pub const MAX_JS_SAFE_INTEGER_U64: u64 = 9_007_199_254_740_991;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    Git,
    NonGit,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceKind {
    LocalCheckout,
    Worktree,
    Directory,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRecord {
    pub project_id: String,
    pub root_path: String,
    pub kind: ProjectKind,
    pub display_name: String,
    #[serde(default)]
    pub project_key: Option<String>,
    #[serde(default)]
    pub custom_name: Option<String>,
    #[serde(default)]
    pub custom_icon_revision: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub archived_at: RequiredNullable<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum UntrustedWorkspaceSourceKind {
    #[serde(rename = "change_request")]
    ChangeRequest,
}

fn positive_safe_integer<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let value = Value::deserialize(deserializer)?;
    let number = value
        .as_u64()
        .or_else(|| {
            value.as_f64().and_then(|number| {
                (number.fract() == 0.0 && number >= 0.0 && number <= MAX_JS_SAFE_INTEGER_U64 as f64)
                    .then_some(number as u64)
            })
        })
        .filter(|number| *number > 0 && *number <= MAX_JS_SAFE_INTEGER_U64);
    number.ok_or_else(|| serde::de::Error::custom("expected a positive safe integer"))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UntrustedWorkspaceSource {
    pub kind: UntrustedWorkspaceSourceKind,
    pub forge: String,
    #[serde(deserialize_with = "positive_safe_integer")]
    pub number: u64,
    pub head_repository: String,
}

fn optional_nonempty_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let value = optional_nonnull::<D, String>(deserializer)?;
    if value.as_deref().is_some_and(str::is_empty) {
        return Err(serde::de::Error::custom("expected a non-empty string"));
    }
    Ok(value)
}

/// Unlike a plain `Option`, the field must be present.
fn nullable_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Option::deserialize(deserializer)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRecord {
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub parent_workspace_id: Option<String>,
    pub workspace_id: String,
    /// Null for a workspace without a project, which lives in a directory of its own.
    #[serde(deserialize_with = "nullable_string")]
    pub project_id: Option<String>,
    pub cwd: String,
    pub kind: WorkspaceKind,
    pub display_name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub head: Option<String>,
    #[serde(default)]
    pub worktree_root: Option<String>,
    #[serde(default)]
    pub base_branch: Option<String>,
    #[serde(default)]
    pub is_paseo_owned_worktree: bool,
    /// Paseo created `cwd` under `<PASEO_HOME>/workspaces`, and an archive disposes of it.
    #[serde(default)]
    pub is_paseo_owned_directory: bool,
    #[serde(default)]
    pub main_repo_root: Option<String>,
    #[serde(
        default,
        deserialize_with = "optional_nonempty_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_manager_plugin_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub archived_at: RequiredNullable<String>,
    #[serde(default)]
    pub auto_archived_change_request_url: Option<String>,
    #[serde(default)]
    pub pinned_at: Option<String>,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub labels: Option<Vec<String>>,
    #[serde(default)]
    pub metadata: JsonObject,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub untrusted_source: Option<UntrustedWorkspaceSource>,
    #[serde(default)]
    pub background: bool,
}

impl WorkspaceRecord {
    fn validate(&self) -> Result<(), String> {
        if self
            .worktree_manager_plugin_id
            .as_deref()
            .is_some_and(str::is_empty)
        {
            return Err("worktreeManagerPluginId must be non-empty".into());
        }
        if let Some(source) = &self.untrusted_source
            && (source.number == 0 || source.number > MAX_JS_SAFE_INTEGER_U64)
        {
            return Err("untrustedSource.number must be a positive safe integer".into());
        }
        Ok(())
    }
}

pub trait RegistryRecord: Clone + Serialize + DeserializeOwned + PartialEq {
    fn id(&self) -> &str;
    fn archived_at(&self) -> Option<&str>;
    fn set_archived_at(&mut self, value: Option<String>);
    fn set_updated_at(&mut self, value: String);
    fn references_checkout(&self, _root: &Path) -> bool {
        false
    }
    fn validate(&self) -> Result<(), String> {
        Ok(())
    }
}

impl RegistryRecord for ProjectRecord {
    fn id(&self) -> &str {
        &self.project_id
    }
    fn archived_at(&self) -> Option<&str> {
        self.archived_at.as_option().map(String::as_str)
    }
    fn set_archived_at(&mut self, value: Option<String>) {
        self.archived_at = RequiredNullable(value);
    }
    fn set_updated_at(&mut self, value: String) {
        self.updated_at = value;
    }
}

impl RegistryRecord for WorkspaceRecord {
    fn references_checkout(&self, root: &Path) -> bool {
        std::iter::once(&self.cwd)
            .chain(&self.worktree_root)
            .any(|path| Path::new(&normalize_path_for_identity(path)).starts_with(root))
    }
    fn id(&self) -> &str {
        &self.workspace_id
    }
    fn archived_at(&self) -> Option<&str> {
        self.archived_at.as_option().map(String::as_str)
    }
    fn set_archived_at(&mut self, value: Option<String>) {
        self.archived_at = RequiredNullable(value);
    }
    fn set_updated_at(&mut self, value: String) {
        self.updated_at = value;
    }
    fn validate(&self) -> Result<(), String> {
        WorkspaceRecord::validate(self)
    }
}

struct Cache<T> {
    removing: HashSet<PathBuf>,
    loaded: bool,
    mutations_blocked: bool,
    baseline: Option<Vec<u8>>,
    order: Vec<String>,
    records: HashMap<String, T>,
    on_change: Option<Box<dyn Fn() + Send + Sync>>,
}

impl<T> Default for Cache<T> {
    fn default() -> Self {
        Self {
            removing: HashSet::new(),
            loaded: false,
            mutations_blocked: false,
            baseline: None,
            order: Vec::new(),
            records: HashMap::new(),
            on_change: None,
        }
    }
}

/// File-backed record storage guarded by the exact bytes observed when the
/// registry was loaded. Replacement publication rechecks those bytes after
/// staging the complete replacement and before every replacing rename attempt,
/// but this is not interprocess compare-and-swap: for an existing file, an
/// uncoordinated writer can still change the path after the final validation
/// read and before that rename attempt. When no file was present at load time,
/// publication uses an atomic no-replace operation so a file created
/// concurrently is preserved rather than overwritten.
pub struct FileBackedRegistry<T> {
    path: PathBuf,
    /// Copied to `path` while that does not exist.
    legacy: Option<PathBuf>,
    state: Arc<Mutex<Cache<T>>>,
}

impl<T> Clone for FileBackedRegistry<T> {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            legacy: self.legacy.clone(),
            state: self.state.clone(),
        }
    }
}

fn io_invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn read_disk_baseline(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

impl<T: RegistryRecord> FileBackedRegistry<T> {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            legacy: None,
            state: Arc::new(Mutex::new(Cache::default())),
        }
    }

    /// Starts from the records of `legacy` while `path` does not exist.
    pub fn migrating_from(mut self, legacy: impl Into<PathBuf>) -> Self {
        self.legacy = Some(legacy.into());
        self
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    pub fn exists_on_disk(&self) -> bool {
        self.path.exists() || self.legacy.as_ref().is_some_and(|path| path.exists())
    }

    fn lock(&self) -> MutexGuard<'_, Cache<T>> {
        self.state.lock().expect("registry mutex poisoned")
    }

    pub fn initialize(&self) -> io::Result<()> {
        let mut state = self.lock();
        if state.loaded {
            return Ok(());
        }
        if let Some(bytes) = read_disk_baseline(&self.path)? {
            let (order, records) = Self::parse(&self.path, &bytes)?;
            state.baseline = Some(bytes);
            state.order = order;
            state.records = records;
        } else if let Some(legacy) = &self.legacy
            && let Some(bytes) = read_disk_baseline(legacy)?
        {
            let (order, records) = Self::parse(legacy, &bytes)?;
            self.persist_staged(&mut state, order, records)?;
        }
        state.loaded = true;
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    fn parse(path: &Path, bytes: &[u8]) -> io::Result<(Vec<String>, HashMap<String, T>)> {
        let text = std::str::from_utf8(bytes).map_err(|error| {
            io_invalid(format!(
                "invalid registry UTF-8 in {}: {error}",
                path.display()
            ))
        })?;
        let values: Vec<Value> = serde_json::from_str(text).map_err(|error| {
            io_invalid(format!(
                "invalid registry JSON in {}: {error}",
                path.display()
            ))
        })?;
        let mut order = Vec::new();
        let mut records = HashMap::new();
        for value in values {
            let record: T = serde_json::from_value(value).map_err(|error| {
                io_invalid(format!(
                    "invalid registry record in {}: {error}",
                    path.display()
                ))
            })?;
            record.validate().map_err(io_invalid)?;
            let id = record.id().to_owned();
            if !records.contains_key(&id) {
                order.push(id.clone());
            }
            records.insert(id, record);
        }
        Ok((order, records))
    }

    fn ensure(&self) -> io::Result<()> {
        if !self.lock().loaded {
            self.initialize()?;
        }
        Ok(())
    }

    fn serialize(order: &[String], records: &HashMap<String, T>) -> io::Result<Vec<u8>> {
        let values: Vec<&T> = order.iter().filter_map(|id| records.get(id)).collect();
        serde_json::to_string_pretty(&values)
            .map(String::into_bytes)
            .map_err(|error| io_invalid(error.to_string()))
    }

    fn validate_disk_baseline(path: &Path, baseline: &Option<Vec<u8>>) -> io::Result<()> {
        if read_disk_baseline(path)?.as_deref() == baseline.as_deref() {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "refusing to replace registry file {}; file was changed, removed, created, or malformed after it was loaded",
                path.display()
            ),
        ))
    }

    fn commit_staged(
        &self,
        state: &mut Cache<T>,
        staged_order: Vec<String>,
        staged_records: HashMap<String, T>,
    ) -> io::Result<()> {
        if staged_order == state.order && staged_records == state.records {
            return Ok(());
        }
        self.persist_staged(state, staged_order, staged_records)
    }

    /// Label transactions must durably write both files, even if the
    /// workspace cache already matches a rollback image.
    fn persist_staged(
        &self,
        state: &mut Cache<T>,
        staged_order: Vec<String>,
        staged_records: HashMap<String, T>,
    ) -> io::Result<()> {
        let mut operations = SystemAtomicFileOperations::new();
        self.commit_staged_with_operations(
            state,
            staged_order,
            staged_records,
            &mut operations,
            |_| Ok(()),
        )
    }

    /// Publish only after the complete temporary file has been staged and the
    /// disk baseline has been rechecked. Replacement retries revalidate after
    /// each backoff and before the next rename attempt. This narrows the
    /// publication race but is not interprocess compare-and-swap: with an
    /// existing baseline, an uncoordinated writer can still change the path
    /// after the final validation read and before that rename attempt. An
    /// initially absent baseline uses atomic no-replace publication, so a
    /// concurrently created file is not replaced.
    fn commit_staged_with_operations(
        &self,
        state: &mut Cache<T>,
        staged_order: Vec<String>,
        staged_records: HashMap<String, T>,
        operations: &mut dyn AtomicFileOperations,
        after_stage: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<()> {
        if state.mutations_blocked {
            return Err(io::Error::other(workspace_labels::STORAGE_UNCERTAIN));
        }
        let serialized = Self::serialize(&staged_order, &staged_records)?;
        let expected_baseline = state.baseline.clone();
        let mut after_stage = Some(after_stage);
        write_file_atomic_with_publication_check(
            &self.path,
            serialized.as_slice(),
            operations,
            move |temporary| {
                if let Some(after_stage) = after_stage.take() {
                    after_stage(temporary)?;
                }
                Self::validate_disk_baseline(&self.path, &expected_baseline)?;
                Ok(if expected_baseline.is_some() {
                    AtomicPublication::Replace
                } else {
                    AtomicPublication::NoReplace
                })
            },
        )?;
        state.baseline = Some(serialized);
        state.order = staged_order;
        state.records = staged_records;
        if let Some(on_change) = &state.on_change {
            on_change();
        }
        Ok(())
    }

    /// Calls `listener` after every change. It runs while the registry is locked, so it must
    /// not use the registry.
    pub fn on_change(&self, listener: Box<dyn Fn() + Send + Sync>) {
        self.lock().on_change = Some(listener);
    }

    pub fn upsert(&self, record: T) -> io::Result<()> {
        record.validate().map_err(io_invalid)?;
        self.ensure()?;
        let mut state = self.lock();
        Self::check_removal(&state, &record)?;
        let mut staged_order = state.order.clone();
        let mut staged_records = state.records.clone();
        let id = record.id().to_owned();
        if !staged_records.contains_key(&id) {
            staged_order.push(id.clone());
        }
        staged_records.insert(id, record);
        self.commit_staged(&mut state, staged_order, staged_records)
    }

    fn check_removal(state: &Cache<T>, record: &T) -> io::Result<()> {
        if record.archived_at().is_none()
            && state
                .removing
                .iter()
                .any(|root| record.references_checkout(root))
        {
            return Err(io::Error::other("Workspace checkout is being removed"));
        }
        Ok(())
    }

    fn update_with_locked(
        &self,
        state: &mut Cache<T>,
        id: &str,
        update: impl FnOnce(&mut T),
    ) -> io::Result<Option<T>> {
        let Some(mut record) = state.records.get(id).cloned() else {
            return Ok(None);
        };
        update(&mut record);
        record.validate().map_err(io_invalid)?;
        Self::check_removal(state, &record)?;
        let staged_order = state.order.clone();
        let mut staged_records = state.records.clone();
        staged_records.insert(id.to_owned(), record.clone());
        self.commit_staged(state, staged_order, staged_records)?;
        Ok(Some(record))
    }

    pub fn update_with(&self, id: &str, update: impl FnOnce(&mut T)) -> io::Result<Option<T>> {
        self.ensure()?;
        let mut state = self.lock();
        self.update_with_locked(&mut state, id, update)
    }

    pub fn archive(&self, id: &str, archived_at: impl Into<String>) -> io::Result<bool> {
        let timestamp = archived_at.into();
        self.ensure()?;
        let mut state = self.lock();
        if state
            .records
            .get(id)
            .is_none_or(|record| record.archived_at().is_some())
        {
            return Ok(false);
        }
        Ok(self
            .update_with_locked(&mut state, id, |record| {
                record.set_updated_at(timestamp.clone());
                record.set_archived_at(Some(timestamp.clone()));
            })?
            .is_some())
    }

    pub fn unarchive(&self, id: &str) -> io::Result<bool> {
        self.ensure()?;
        let mut state = self.lock();
        if state
            .records
            .get(id)
            .is_none_or(|record| record.archived_at().is_none())
        {
            return Ok(false);
        }
        Ok(self
            .update_with_locked(&mut state, id, |record| record.set_archived_at(None))?
            .is_some())
    }

    pub fn remove(&self, id: &str) -> io::Result<bool> {
        self.ensure()?;
        let mut state = self.lock();
        if !state.records.contains_key(id) {
            return Ok(false);
        }
        let mut staged_order = state.order.clone();
        let mut staged_records = state.records.clone();
        staged_records.remove(id);
        staged_order.retain(|existing| existing != id);
        self.commit_staged(&mut state, staged_order, staged_records)?;
        Ok(true)
    }

    pub fn list_all(&self) -> io::Result<Vec<T>> {
        self.ensure()?;
        let state = self.lock();
        Ok(state
            .order
            .iter()
            .filter_map(|id| state.records.get(id).cloned())
            .collect())
    }

    pub fn list_active(&self) -> io::Result<Vec<T>> {
        Ok(self
            .list_all()?
            .into_iter()
            .filter(|record| record.archived_at().is_none())
            .collect())
    }

    pub fn get(&self, id: &str) -> io::Result<Option<T>> {
        self.ensure()?;
        Ok(self.lock().records.get(id).cloned())
    }
}

pub struct RegistryPaths {
    pub projects_file: PathBuf,
    pub workspaces_file: PathBuf,
    /// What daemons before upstream 0.22 use. They drop the whole file over a record without a
    /// project, so it is copied to `workspaces_file` once and never read or written again.
    pub legacy_workspaces_file: PathBuf,
}

impl RegistryPaths {
    pub fn new(paseo_home: impl Into<PathBuf>) -> Self {
        let root = paseo_home.into().join("projects");
        Self {
            projects_file: root.join("projects.json"),
            workspaces_file: root.join("workspaces.v2.json"),
            legacy_workspaces_file: root.join("workspaces.json"),
        }
    }
}

pub type ProjectRegistry = FileBackedRegistry<ProjectRecord>;
pub type WorkspaceRegistry = FileBackedRegistry<WorkspaceRecord>;

impl RegistryPaths {
    pub fn workspace_registry(self) -> WorkspaceRegistry {
        WorkspaceRegistry::new(self.workspaces_file).migrating_from(self.legacy_workspaces_file)
    }
}

/// Keep new workspace and agent registrations out of a checkout during Git
/// removal without holding the registry mutex while running Git.
pub struct CheckoutRemoval<'a> {
    registry: &'a WorkspaceRegistry,
    root: PathBuf,
}

impl Drop for CheckoutRemoval<'_> {
    fn drop(&mut self) {
        self.registry.lock().removing.remove(&self.root);
    }
}

impl ProjectRegistry {
    /// None as well for a workspace without a project.
    pub fn of_workspace(&self, workspace: &WorkspaceRecord) -> io::Result<Option<ProjectRecord>> {
        match &workspace.project_id {
            Some(id) => self.get(id),
            None => Ok(None),
        }
    }
}

impl WorkspaceRegistry {
    /// The caller supplies the canonical checkout root. Reserve before reading
    /// active records so resolving their real paths never holds the cache lock.
    pub fn reserve_checkout_removal(&self, root: &Path) -> io::Result<Option<CheckoutRemoval<'_>>> {
        if !self.lock().removing.insert(root.to_owned()) {
            return Ok(None);
        }
        let reservation = CheckoutRemoval {
            registry: self,
            root: root.to_owned(),
        };
        if self
            .list_active()?
            .iter()
            .any(|record| record.references_checkout(root))
        {
            return Ok(None);
        }
        Ok(Some(reservation))
    }
}

pub fn apply_metadata_patch(metadata: &mut JsonObject, patch: JsonObject) {
    for (key, value) in patch {
        if value.is_null() {
            metadata.remove(&key);
        } else {
            metadata.insert(key, value);
        }
    }
}

pub fn patch_workspace_metadata(
    registry: &WorkspaceRegistry,
    id: &str,
    patch: JsonObject,
) -> io::Result<Option<WorkspaceRecord>> {
    registry.update_with(id, |record| {
        apply_metadata_patch(&mut record.metadata, patch)
    })
}

pub fn random_prefixed_id(prefix: &str) -> String {
    let hex = uuid::Uuid::new_v4().simple().to_string();
    format!("{prefix}_{}", &hex[..16])
}

pub fn generate_workspace_id() -> String {
    random_prefixed_id("wks")
}
pub fn generate_project_id() -> String {
    random_prefixed_id("prj")
}

pub fn derive_workspace_display_name(cwd: &str, branch: Option<&str>) -> String {
    branch
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("HEAD"))
        .map(str::to_owned)
        .unwrap_or_else(|| last_path_segment(cwd))
}

pub fn create_project_record(root_path: String, kind: ProjectKind, now: String) -> ProjectRecord {
    let display_name = last_path_segment(&root_path);
    create_project_record_with_details(root_path, kind, display_name, now, None)
}

pub fn create_project_record_with_details(
    root_path: String,
    kind: ProjectKind,
    display_name: String,
    now: String,
    project_key: Option<String>,
) -> ProjectRecord {
    ProjectRecord {
        project_id: generate_project_id(),
        root_path,
        kind,
        display_name,
        project_key,
        custom_name: None,
        custom_icon_revision: None,
        created_at: now.clone(),
        updated_at: now,
        archived_at: RequiredNullable::null(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckoutPlacementInput {
    pub is_git: bool,
    pub current_branch: Option<String>,
    pub worktree_root: Option<String>,
    pub is_paseo_owned_worktree: bool,
    pub main_repo_root: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspacePlacement {
    pub cwd: String,
    pub kind: WorkspaceKind,
    pub display_name: String,
    pub branch: Option<String>,
    pub worktree_root: Option<String>,
    pub base_branch: Option<String>,
    pub is_paseo_owned_worktree: bool,
    pub main_repo_root: Option<String>,
}

fn normalized_checkout_branch(branch: Option<&str>) -> Option<String> {
    branch
        .map(str::trim)
        .filter(|branch| !branch.is_empty() && !branch.eq_ignore_ascii_case("HEAD"))
        .map(str::to_owned)
}

pub fn initial_checkout_workspace_placement(
    cwd: &str,
    checkout: &CheckoutPlacementInput,
) -> WorkspacePlacement {
    let branch = normalized_checkout_branch(checkout.current_branch.as_deref());
    WorkspacePlacement {
        cwd: cwd.to_owned(),
        kind: if !checkout.is_git {
            WorkspaceKind::Directory
        } else if checkout.main_repo_root.is_some() {
            WorkspaceKind::Worktree
        } else {
            WorkspaceKind::LocalCheckout
        },
        display_name: derive_workspace_display_name(cwd, branch.as_deref()),
        branch,
        worktree_root: if checkout.is_git {
            Some(
                checkout
                    .worktree_root
                    .clone()
                    .unwrap_or_else(|| cwd.to_owned()),
            )
        } else {
            None
        },
        base_branch: None,
        is_paseo_owned_worktree: checkout.is_git && checkout.is_paseo_owned_worktree,
        main_repo_root: if checkout.is_git {
            checkout.main_repo_root.clone()
        } else {
            None
        },
    }
}

/// Reconcile live placement facts without rewriting the durable display name
/// or selected base branch. A missing checkout is an absence, not an observation.
pub fn reconcile_workspace_placement(
    workspace: &WorkspaceRecord,
    checkout: Option<&CheckoutPlacementInput>,
    updated_at: &str,
) -> Option<WorkspaceRecord> {
    let checkout = checkout?;
    let observed = initial_checkout_workspace_placement(&workspace.cwd, checkout);
    let mut next = workspace.clone();
    let mut changed = false;
    if next.kind != observed.kind {
        next.kind = observed.kind;
        changed = true;
    }
    if next.branch != observed.branch {
        next.branch = observed.branch;
        changed = true;
    }
    if next.worktree_root != observed.worktree_root {
        next.worktree_root = observed.worktree_root;
        changed = true;
    }
    if next.is_paseo_owned_worktree != observed.is_paseo_owned_worktree {
        next.is_paseo_owned_worktree = observed.is_paseo_owned_worktree;
        changed = true;
    }
    if next.main_repo_root != observed.main_repo_root {
        next.main_repo_root = observed.main_repo_root;
        changed = true;
    }
    if !changed {
        return None;
    }
    next.updated_at = updated_at.to_owned();
    Some(next)
}

pub struct ProjectAllocationInput {
    pub root_path: String,
    pub kind: ProjectKind,
    pub display_name: String,
    pub project_key: Option<String>,
    pub timestamp: String,
}

pub fn get_or_create_active_project_by_root(
    registry: &ProjectRegistry,
    root_path: &str,
    kind: ProjectKind,
    now: String,
) -> io::Result<ProjectRecord> {
    let display_name = last_path_segment(root_path);
    get_or_create_active_project(
        registry,
        ProjectAllocationInput {
            root_path: root_path.to_owned(),
            kind,
            display_name,
            project_key: None,
            timestamp: now,
        },
    )
}

pub fn get_or_create_active_project(
    registry: &ProjectRegistry,
    input: ProjectAllocationInput,
) -> io::Result<ProjectRecord> {
    registry.ensure()?;
    let mut state = registry.lock();
    let mut candidates: Vec<ProjectRecord> = state
        .order
        .iter()
        .filter_map(|id| state.records.get(id))
        .filter(|project| {
            project.archived_at().is_none()
                && are_equivalent_paths(&project.root_path, &input.root_path)
        })
        .cloned()
        .collect();
    candidates.sort_by(|left, right| {
        left.created_at
            .cmp(&right.created_at)
            .then(left.project_id.cmp(&right.project_id))
    });
    let mut staged_order = state.order.clone();
    let mut staged_records = state.records.clone();
    let record = if let Some(active) = candidates.into_iter().next() {
        if active.kind == input.kind && active.project_key == input.project_key {
            return Ok(active);
        }
        let mut refreshed = active;
        refreshed.kind = input.kind;
        refreshed.project_key = input.project_key.clone();
        refreshed.updated_at = input.timestamp.clone();
        staged_records.insert(refreshed.project_id.clone(), refreshed.clone());
        refreshed
    } else {
        loop {
            let project_id = generate_project_id();
            if staged_records.contains_key(&project_id) {
                continue;
            }
            let mut record = create_project_record_with_details(
                input.root_path.clone(),
                input.kind,
                input.display_name.clone(),
                input.timestamp.clone(),
                input.project_key.clone(),
            );
            record.project_id = project_id.clone();
            staged_order.push(project_id.clone());
            staged_records.insert(project_id, record.clone());
            break record;
        }
    };
    registry.commit_staged(&mut state, staged_order, staged_records)?;
    Ok(record)
}

pub fn create_workspace_record(
    project_id: impl Into<Option<String>>,
    cwd: String,
    kind: WorkspaceKind,
    display_name: String,
    now: String,
) -> WorkspaceRecord {
    WorkspaceRecord {
        parent_workspace_id: None,
        workspace_id: generate_workspace_id(),
        project_id: project_id.into(),
        cwd,
        kind,
        display_name,
        title: None,
        branch: None,
        head: None,
        worktree_root: None,
        base_branch: None,
        is_paseo_owned_worktree: false,
        is_paseo_owned_directory: false,
        main_repo_root: None,
        worktree_manager_plugin_id: None,
        created_at: now.clone(),
        updated_at: now,
        archived_at: RequiredNullable::null(),
        auto_archived_change_request_url: None,
        pinned_at: None,
        labels: None,
        metadata: Map::new(),
        untrusted_source: None,
        background: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atomic_file::{AtomicFileOperations, SystemAtomicFileOperations};
    use std::collections::HashMap;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    fn workspace() -> WorkspaceRecord {
        create_workspace_record(
            "prj_0123456789abcdef".to_owned(),
            "/repo".into(),
            WorkspaceKind::Directory,
            "repo".into(),
            "2026-01-01T00:00:00.000Z".into(),
        )
    }

    fn stage_insert(
        state: &Cache<WorkspaceRecord>,
        record: WorkspaceRecord,
    ) -> (Vec<String>, HashMap<String, WorkspaceRecord>) {
        let mut staged_order = state.order.clone();
        let mut staged_records = state.records.clone();
        staged_order.push(record.workspace_id.clone());
        staged_records.insert(record.workspace_id.clone(), record);
        (staged_order, staged_records)
    }

    #[test]
    fn checkout_removal_excludes_new_references_until_release() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let registry = WorkspaceRegistry::new(temp.path().join("workspaces.json"));
        let root = temp.path().canonicalize()?.join("tree");
        fs::create_dir(&root)?;
        let mut sibling = workspace();
        sibling.cwd = root.join("src").to_string_lossy().into_owned();
        registry.upsert(sibling.clone())?;
        assert!(registry.reserve_checkout_removal(&root)?.is_none());
        registry.archive(&sibling.workspace_id, "2026-01-02T00:00:00Z")?;
        let removal = registry.reserve_checkout_removal(&root)?.unwrap();
        assert!(registry.clone().unarchive(&sibling.workspace_id).is_err());
        assert!(registry.clone().upsert(sibling.clone()).is_err());
        registry.upsert(workspace())?;
        assert_eq!(registry.list_active()?.len(), 1);
        drop(removal);
        assert!(registry.unarchive(&sibling.workspace_id)?);
        Ok(())
    }

    #[test]
    fn registry_rechecks_baseline_after_temp_file_is_staged() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("workspaces.json");
        fs::write(&path, b"[]").expect("seed empty registry");
        let registry = FileBackedRegistry::<WorkspaceRecord>::new(&path);
        registry.initialize().expect("initialize empty registry");

        let mut state = registry.lock();
        let (staged_order, staged_records) = stage_insert(&state, workspace());
        let changed_path = path.clone();
        let changed = b"[{\"workspaceId\":";
        let mut operations = SystemAtomicFileOperations::new();
        let error = registry
            .commit_staged_with_operations(
                &mut state,
                staged_order,
                staged_records,
                &mut operations,
                move |temporary| {
                    assert!(temporary.exists());
                    assert_ne!(temporary, changed_path.as_path());
                    fs::write(&changed_path, changed)?;
                    Ok(())
                },
            )
            .expect_err("stage-time external change must reject publication");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read(&path).expect("changed registry").as_slice(),
            changed
        );
        assert_eq!(state.baseline.as_deref(), Some(&b"[]"[..]));
        assert!(state.order.is_empty());
        assert!(state.records.is_empty());
    }

    struct ChangeDestinationDuringFirstBackoff {
        destination: PathBuf,
        payload: &'static [u8],
        attempts: usize,
        changed: bool,
        now: u64,
    }

    impl AtomicFileOperations for ChangeDestinationDuringFirstBackoff {
        fn platform(&self) -> crate::atomic_file::AtomicPlatform {
            crate::atomic_file::AtomicPlatform::Windows
        }

        fn rename(&mut self, source: &Path, destination: &Path) -> io::Result<()> {
            self.attempts += 1;
            if self.attempts == 1 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "destination held open",
                ));
            }
            fs::rename(source, destination)
        }

        fn now_ms(&mut self) -> u64 {
            self.now
        }

        fn sleep_ms(&mut self, milliseconds: u64) {
            if !self.changed {
                fs::write(&self.destination, self.payload).expect("external backoff write");
                self.changed = true;
            }
            self.now += milliseconds;
        }
    }

    #[test]
    fn retryable_replacement_failure_revalidates_changed_baseline_before_retry() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("workspaces.json");
        fs::write(&path, b"[]").expect("seed empty registry");
        let registry = FileBackedRegistry::<WorkspaceRecord>::new(&path);
        registry.initialize().expect("initialize empty registry");

        let mut state = registry.lock();
        let (staged_order, staged_records) = stage_insert(&state, workspace());
        let external = b"[{\"workspaceId\":";
        let mut operations = ChangeDestinationDuringFirstBackoff {
            destination: path.clone(),
            payload: external,
            attempts: 0,
            changed: false,
            now: 0,
        };
        let error = registry
            .commit_staged_with_operations(
                &mut state,
                staged_order,
                staged_records,
                &mut operations,
                |_| Ok(()),
            )
            .expect_err("changed baseline must reject the replacement retry");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(operations.attempts, 1);
        assert!(operations.changed);
        assert_eq!(
            fs::read(&path).expect("changed registry").as_slice(),
            external
        );
        assert_eq!(state.baseline.as_deref(), Some(&b"[]"[..]));
        assert!(state.order.is_empty());
        assert!(state.records.is_empty());
        assert_eq!(
            fs::read_dir(temp.path())
                .expect("directory")
                .map(|entry| entry.expect("entry").file_name())
                .collect::<Vec<_>>(),
            vec![std::ffi::OsString::from("workspaces.json")]
        );
    }

    struct CreateDestinationOnNoReplace {
        destination: PathBuf,
        payload: &'static [u8],
        inner: SystemAtomicFileOperations,
    }

    impl AtomicFileOperations for CreateDestinationOnNoReplace {
        fn platform(&self) -> crate::atomic_file::AtomicPlatform {
            self.inner.platform()
        }

        fn rename(&mut self, source: &Path, destination: &Path) -> io::Result<()> {
            self.inner.rename(source, destination)
        }

        fn rename_no_replace(&mut self, source: &Path, destination: &Path) -> io::Result<()> {
            fs::write(&self.destination, self.payload)?;
            self.inner.rename_no_replace(source, destination)
        }

        fn now_ms(&mut self) -> u64 {
            self.inner.now_ms()
        }

        fn sleep_ms(&mut self, milliseconds: u64) {
            self.inner.sleep_ms(milliseconds);
        }
    }

    #[test]
    fn absent_baseline_no_replace_publication_preserves_created_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("workspaces.json");
        let registry = FileBackedRegistry::<WorkspaceRecord>::new(&path);
        registry.initialize().expect("initialize absent registry");

        let mut state = registry.lock();
        let (staged_order, staged_records) = stage_insert(&state, workspace());
        let external = b"[{\"workspaceId\":\"external\"}]";
        let mut operations = CreateDestinationOnNoReplace {
            destination: path.clone(),
            payload: external,
            inner: SystemAtomicFileOperations::new(),
        };
        let error = registry
            .commit_staged_with_operations(
                &mut state,
                staged_order,
                staged_records,
                &mut operations,
                |_| Ok(()),
            )
            .expect_err("concurrently created registry must not be replaced");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read(&path).expect("external registry").as_slice(),
            external
        );
        assert!(state.baseline.is_none());
        assert!(state.order.is_empty());
        assert!(state.records.is_empty());
        assert_eq!(
            fs::read_dir(temp.path())
                .expect("directory")
                .map(|entry| entry.expect("entry").file_name())
                .collect::<Vec<_>>(),
            vec![std::ffi::OsString::from("workspaces.json")]
        );
    }
}
