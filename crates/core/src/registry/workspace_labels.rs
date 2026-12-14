//! Two-file label transactions. The registry lock covers planning, both file
//! publications and any rollback, so a concurrent title/pin/archive mutation
//! cannot be overwritten by a stale workspace image.

use super::{Cache, WorkspaceRecord, WorkspaceRegistry, read_disk_baseline};
use crate::{storage_json::optional_nonnull, write_json_file_atomic};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{fs, io, path::Path};

pub const STORAGE_UNCERTAIN: &str =
    "Workspace label storage outcome is uncertain; restart the daemon before retrying";

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Prepared,
    Committed,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct WorkspaceImage {
    workspace_id: String,
    #[serde(
        default,
        deserialize_with = "optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    labels: Option<Vec<String>>,
    updated_at: String,
}

impl From<&WorkspaceRecord> for WorkspaceImage {
    fn from(record: &WorkspaceRecord) -> Self {
        Self {
            workspace_id: record.workspace_id.clone(),
            labels: record.labels.clone(),
            updated_at: record.updated_at.clone(),
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Transaction<L> {
    phase: Phase,
    before_labels: Vec<L>,
    after_labels: Vec<L>,
    before_workspaces: Vec<WorkspaceImage>,
    after_workspaces: Vec<WorkspaceImage>,
}

fn read_optional<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    read_disk_baseline(path)?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(io::Error::from))
        .transpose()
}

/// The daemon supplies its wire definition type so the on-disk palette is
/// validated by the same deserializer without a core -> protocol dependency.
pub struct WorkspaceLabelCatalog<L> {
    workspaces: WorkspaceRegistry,
    labels: Vec<L>,
}

pub struct LabelAssignment<L> {
    pub label: L,
    pub workspace_labels: Vec<String>,
    pub catalog_changed: bool,
    pub workspace_changed: bool,
}

impl<L: Clone + PartialEq + Serialize + DeserializeOwned> WorkspaceLabelCatalog<L> {
    pub fn open(workspaces: &WorkspaceRegistry) -> io::Result<Self> {
        let mut catalog = Self {
            workspaces: workspaces.clone(),
            labels: Vec::new(),
        };
        let path = catalog.transaction_path();
        let transaction = read_optional::<Transaction<L>>(&path)?;
        if let Some(tx) = &transaction
            && tx.phase == Phase::Prepared
        {
            workspaces.ensure()?;
            catalog.rollback(&mut workspaces.lock(), tx)?;
        } else {
            // A committed marker is cleanup only. Newer writes can already
            // exist, so never replay either of its images.
            catalog.labels = read_optional(&catalog.catalog_path())?.unwrap_or_default();
            if transaction.is_some() {
                let _ = fs::remove_file(path);
            }
        }
        Ok(catalog)
    }

    fn catalog_path(&self) -> std::path::PathBuf {
        self.workspaces
            .path()
            .with_file_name("workspace-labels.json")
    }

    fn transaction_path(&self) -> std::path::PathBuf {
        self.workspaces
            .path()
            .with_file_name("workspace-labels.transaction.json")
    }

    pub fn labels(&self) -> &[L] {
        &self.labels
    }

    pub fn mutations_blocked(&self) -> bool {
        self.workspaces.lock().mutations_blocked
    }

    fn apply_images(
        records: &mut std::collections::HashMap<String, WorkspaceRecord>,
        images: &[WorkspaceImage],
    ) {
        for image in images {
            if let Some(record) = records.get_mut(&image.workspace_id) {
                record.labels.clone_from(&image.labels);
                record.updated_at.clone_from(&image.updated_at);
            }
        }
    }

    fn write_images(
        &self,
        state: &mut Cache<WorkspaceRecord>,
        images: &[WorkspaceImage],
    ) -> io::Result<()> {
        let mut records = state.records.clone();
        Self::apply_images(&mut records, images);
        self.workspaces
            .persist_staged(state, state.order.clone(), records)
    }

    fn rollback(
        &mut self,
        state: &mut Cache<WorkspaceRecord>,
        tx: &Transaction<L>,
    ) -> io::Result<()> {
        write_json_file_atomic(&self.catalog_path(), &tx.before_labels)?;
        self.write_images(state, &tx.before_workspaces)?;
        fs::remove_file(self.transaction_path())?;
        self.labels.clone_from(&tx.before_labels);
        Ok(())
    }

    /// A missing or archived workspace returns None. The planner can only
    /// change the catalog and the workspace's list of assigned names.
    pub fn commit_assignment(
        &mut self,
        workspace_id: &str,
        now: String,
        plan: impl FnOnce(&mut Vec<L>, &mut Vec<String>) -> L,
    ) -> io::Result<Option<LabelAssignment<L>>> {
        let registry = self.workspaces.clone();
        registry.ensure()?;
        let mut state = registry.lock();
        if state.mutations_blocked {
            return Err(io::Error::other(STORAGE_UNCERTAIN));
        }
        let Some(record) = state
            .records
            .get(workspace_id)
            .filter(|record| record.archived_at.as_option().is_none())
        else {
            return Ok(None);
        };
        let mut after_labels = self.labels.clone();
        let mut names = record.labels.clone().unwrap_or_default();
        let label = plan(&mut after_labels, &mut names);
        let workspace_changed = names != record.labels.as_deref().unwrap_or_default();
        let catalog_changed = after_labels != self.labels;
        if workspace_changed || catalog_changed {
            let mut tx = Transaction {
                phase: Phase::Prepared,
                before_labels: self.labels.clone(),
                after_labels,
                before_workspaces: Vec::new(),
                after_workspaces: Vec::new(),
            };
            if workspace_changed {
                tx.before_workspaces.push(WorkspaceImage::from(record));
                tx.after_workspaces.push(WorkspaceImage {
                    workspace_id: workspace_id.to_owned(),
                    labels: (!names.is_empty()).then(|| names.clone()),
                    updated_at: now,
                });
            }
            self.persist(&mut state, tx)?;
        }
        Ok(Some(LabelAssignment {
            label,
            workspace_labels: names,
            catalog_changed,
            workspace_changed,
        }))
    }

    fn persist(
        &mut self,
        state: &mut Cache<WorkspaceRecord>,
        mut tx: Transaction<L>,
    ) -> io::Result<()> {
        let path = self.transaction_path();
        let result = (|| {
            write_json_file_atomic(&path, &tx)?;
            write_json_file_atomic(&self.catalog_path(), &tx.after_labels)?;
            self.write_images(state, &tx.after_workspaces)?;
            tx.phase = Phase::Committed;
            write_json_file_atomic(&path, &tx)
        })();
        if let Err(error) = result {
            // An ambiguous commit must not be followed by any registry
            // mutation until recovery can determine the durable outcome.
            tx.phase = Phase::Prepared;
            match read_optional::<Transaction<L>>(&path) {
                Ok(None) => return Err(error),
                Ok(Some(durable)) if durable == tx && self.rollback(state, &durable).is_ok() => {
                    return Err(error);
                }
                _ => {}
            }
            Self::apply_images(&mut state.records, &tx.before_workspaces);
            state.mutations_blocked = true;
            return Err(io::Error::other(STORAGE_UNCERTAIN));
        }
        self.labels = tx.after_labels;
        let _ = fs::remove_file(path);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{WorkspaceKind, create_workspace_record};
    use serde_json::{Value, json};

    fn seed(root: &Path) -> WorkspaceRegistry {
        let registry = WorkspaceRegistry::new(root.join("workspaces.json"));
        let mut record = create_workspace_record(
            "p".into(),
            "/repo".into(),
            WorkspaceKind::Directory,
            "repo".into(),
            "current".into(),
        );
        record.workspace_id = "w".into();
        record.title = Some("Independent edit".into());
        record.labels = Some(vec!["Current".into()]);
        registry.upsert(record).unwrap();
        registry
    }

    #[test]
    fn prepared_restores_only_label_fields_and_committed_is_cleanup_only() {
        for phase in ["prepared", "committed"] {
            let home = tempfile::tempdir().unwrap();
            let registry = seed(home.path());
            let journal = home.path().join("workspace-labels.transaction.json");
            let catalog = home.path().join("workspace-labels.json");
            let current = json!([{"name":"Current","color":"teal"}]);
            write_json_file_atomic(&catalog, &current).unwrap();
            let transaction = json!({
                "phase": phase,
                "beforeLabels": [{"name":"Before","color":"violet"}],
                "afterLabels": [{"name":"After","color":"red"}],
                "beforeWorkspaces": [
                    {"workspaceId":"w","updatedAt":"before"},
                    {"workspaceId":"missing","labels":["Before"],"updatedAt":"before"}
                ],
                "afterWorkspaces": [{"workspaceId":"w","labels":["After"],"updatedAt":"after"}]
            });
            write_json_file_atomic(&journal, &transaction).unwrap();
            let loaded = WorkspaceLabelCatalog::<Value>::open(&registry).unwrap();
            assert!(!journal.exists());
            let expected = if phase == "prepared" {
                &transaction["beforeLabels"]
            } else {
                &current
            };
            assert_eq!(loaded.labels(), expected.as_array().unwrap());
            assert_eq!(
                read_optional::<Value>(&catalog).unwrap().as_ref(),
                Some(expected)
            );
            let records = WorkspaceRegistry::new(registry.path()).list_all().unwrap();
            assert_eq!(records, registry.list_all().unwrap());
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].title.as_deref(), Some("Independent edit"));
            if phase == "prepared" {
                assert_eq!(records[0].updated_at, "before");
                assert_eq!(records[0].labels, None);
            } else {
                assert_eq!(records[0].updated_at, "current");
                assert_eq!(records[0].labels, Some(vec!["Current".into()]));
            }
        }
    }

    #[test]
    fn failed_catalog_rollback_freezes_registry_until_recovery() {
        let home = tempfile::tempdir().unwrap();
        let registry = seed(home.path());
        let mut store = WorkspaceLabelCatalog::<Value>::open(&registry).unwrap();
        // Make the catalog destination unavailable even for rollback.
        fs::create_dir(store.catalog_path()).unwrap();
        let result = store.commit_assignment("w", "now".into(), |labels, names| {
            let label = json!({"name":"New","color":"red"});
            labels.push(label.clone());
            names.push("New".into());
            label
        });
        assert!(matches!(result, Err(error) if error.to_string() == STORAGE_UNCERTAIN));
        assert!(registry.archive("w", "later").is_err());
        let journal = read_optional::<Value>(&store.transaction_path())
            .unwrap()
            .unwrap();
        assert_eq!(
            journal,
            json!({
                "phase":"prepared",
                "beforeLabels":[],
                "afterLabels":[{"name":"New","color":"red"}],
                "beforeWorkspaces":[{"workspaceId":"w","labels":["Current"],"updatedAt":"current"}],
                "afterWorkspaces":[{"workspaceId":"w","labels":["Current","New"],"updatedAt":"now"}]
            })
        );
        fs::remove_dir(store.catalog_path()).unwrap();
        let restarted = WorkspaceRegistry::new(registry.path());
        WorkspaceLabelCatalog::<Value>::open(&restarted).unwrap();
        assert!(!store.transaction_path().exists());
        assert_eq!(restarted.list_all().unwrap(), registry.list_all().unwrap());
        assert!(restarted.archive("w", "later").unwrap());
    }
}
