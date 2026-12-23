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

/// Keep wire-specific normalization and palette types outside core.
pub trait LabelRules<L> {
    type Color;
    fn normalize(name: &str) -> String;
    fn name(label: &L) -> &str;
    fn edit(label: &mut L, name: Option<String>, color: Option<Self::Color>);

    fn key(name: &str) -> String {
        Self::normalize(name).to_lowercase()
    }

    fn require_name(name: &str) -> Result<String, LabelError> {
        let name = Self::normalize(name);
        if name.is_empty() {
            Err(LabelError::Empty)
        } else {
            Ok(name)
        }
    }
}

#[derive(Debug)]
pub enum LabelError {
    Empty,
    NotFound,
    NameTaken,
    Storage(io::Error),
}

impl From<io::Error> for LabelError {
    fn from(error: io::Error) -> Self {
        Self::Storage(error)
    }
}

#[derive(Debug)]
pub struct LabelEdit<L> {
    pub label: L,
    pub changed: bool,
    pub previous_name: Option<String>,
    pub workspace_ids: Vec<String>,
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

    pub fn update_label<R: LabelRules<L>>(
        &mut self,
        name: &str,
        new_name: Option<&str>,
        color: Option<R::Color>,
        now: String,
    ) -> Result<LabelEdit<L>, LabelError> {
        let key = R::require_name(name)?.to_lowercase();
        let new_name = new_name.map(R::require_name).transpose()?;
        let mut labels = self.labels.clone();
        let index = labels
            .iter()
            .position(|l| R::key(R::name(l)) == key)
            .ok_or(LabelError::NotFound)?;
        if let Some(name) = &new_name {
            let to = name.to_lowercase();
            if to != key && labels.iter().any(|l| R::key(R::name(l)) == to) {
                return Err(LabelError::NameTaken);
            }
        }
        let old = R::name(&labels[index]).to_owned();
        R::edit(&mut labels[index], new_name, color);
        let label = labels[index].clone();
        let changed = label != self.labels[index];
        let previous_name = (old != R::name(&label)).then_some(old);
        let workspace_ids = if changed {
            self.commit_edit::<R>(
                labels,
                previous_name.as_ref().and(Some(key.as_str())),
                Some(R::name(&label)),
                now,
            )?
        } else {
            Vec::new()
        };
        Ok(LabelEdit {
            label,
            changed,
            previous_name,
            workspace_ids,
        })
    }

    pub fn delete_label<R: LabelRules<L>>(
        &mut self,
        name: &str,
        now: String,
    ) -> Result<(Option<String>, Vec<String>), LabelError> {
        let key = R::require_name(name)?.to_lowercase();
        let Some(index) = self.labels.iter().position(|l| R::key(R::name(l)) == key) else {
            return Ok((None, Vec::new()));
        };
        let mut labels = self.labels.clone();
        let removed = labels.remove(index);
        let ids = self.commit_edit::<R>(labels, Some(&key), None, now)?;
        Ok((Some(R::name(&removed).to_owned()), ids))
    }

    pub fn inspect_delete<R: LabelRules<L>>(&self, name: &str) -> Result<usize, LabelError> {
        let key = R::require_name(name)?.to_lowercase();
        self.workspaces.ensure()?;
        Ok(self
            .workspaces
            .lock()
            .records
            .values()
            .filter(|record| record.labels.iter().flatten().any(|n| R::key(n) == key))
            .count())
    }

    fn commit_edit<R: LabelRules<L>>(
        &mut self,
        after_labels: Vec<L>,
        from: Option<&str>,
        to: Option<&str>,
        now: String,
    ) -> io::Result<Vec<String>> {
        let registry = self.workspaces.clone();
        registry.ensure()?;
        let mut state = registry.lock();
        if state.mutations_blocked {
            return Err(io::Error::other(STORAGE_UNCERTAIN));
        }
        let mut tx = Transaction {
            phase: Phase::Prepared,
            before_labels: self.labels.clone(),
            after_labels,
            before_workspaces: Vec::new(),
            after_workspaces: Vec::new(),
        };
        let mut ids = Vec::new();
        if let Some(key) = from {
            for id in &state.order {
                let record = &state.records[id];
                let Some(names) = &record.labels else {
                    continue;
                };
                if !names.iter().any(|n| R::key(n) == key) {
                    continue;
                }
                let next: Vec<_> = names
                    .iter()
                    .filter_map(|n| {
                        if R::key(n) == key {
                            to.map(str::to_owned)
                        } else {
                            Some(n.clone())
                        }
                    })
                    .collect();
                ids.push(id.clone());
                tx.before_workspaces.push(WorkspaceImage::from(record));
                tx.after_workspaces.push(WorkspaceImage {
                    workspace_id: id.clone(),
                    labels: (!next.is_empty()).then_some(next),
                    updated_at: now.clone(),
                });
            }
        }
        self.persist(&mut state, tx)?;
        Ok(ids)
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
            "p".to_owned(),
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

    struct Rules;
    impl LabelRules<Value> for Rules {
        type Color = &'static str;
        fn normalize(name: &str) -> String {
            name.trim().into()
        }
        fn name(label: &Value) -> &str {
            label["name"].as_str().unwrap()
        }
        fn edit(label: &mut Value, name: Option<String>, color: Option<Self::Color>) {
            if let Some(name) = name {
                label["name"] = json!(name);
            }
            if let Some(color) = color {
                label["color"] = json!(color);
            }
        }
    }

    #[test]
    fn edits_rewrite_all_assignments_only_when_needed() {
        let home = tempfile::tempdir().unwrap();
        let registry = seed(home.path());
        let mut second = registry.list_all().unwrap().remove(0);
        second.workspace_id = "second".into();
        second.labels = Some(vec!["Other".into(), "CURRENT".into()]);
        registry.upsert(second).unwrap();
        let mut store = WorkspaceLabelCatalog::<Value>::open(&registry).unwrap();
        store.labels = vec![
            json!({"name":"Current","color":"red"}),
            json!({"name":"Other","color":"blue"}),
        ];
        let before = registry.list_all().unwrap();
        assert_eq!(store.inspect_delete::<Rules>(" current ").unwrap(), 2);
        assert!(matches!(
            store.update_label::<Rules>("current", Some("OTHER"), Some("green"), "1".into()),
            Err(LabelError::NameTaken)
        ));
        assert!(matches!(
            store.update_label::<Rules>("absent", None, None, "1".into()),
            Err(LabelError::NotFound)
        ));
        assert_eq!(store.labels[0]["color"], "red");
        let edit = store
            .update_label::<Rules>("current", None, Some("green"), "1".into())
            .unwrap();
        assert!(edit.workspace_ids.is_empty());
        assert_eq!(edit.label["color"], "green");
        assert_eq!(before, registry.list_all().unwrap());
        for (old, new) in [("Current", "CURRENT"), ("CURRENT", "New")] {
            let edit = store
                .update_label::<Rules>(old, Some(new), None, "2".into())
                .unwrap();
            assert_eq!(edit.previous_name.as_deref(), Some(old));
            assert_eq!(edit.workspace_ids.len(), 2);
            assert!(
                WorkspaceRegistry::new(registry.path())
                    .list_all()
                    .unwrap()
                    .iter()
                    .all(|r| r.labels.as_ref().unwrap().last().unwrap() == new)
            );
        }
        assert_eq!(
            store
                .delete_label::<Rules>("NEW", "3".into())
                .unwrap()
                .1
                .len(),
            2
        );
        assert_eq!(
            store.delete_label::<Rules>("New", "4".into()).unwrap(),
            (None, vec![])
        );
        let records = WorkspaceRegistry::new(registry.path()).list_all().unwrap();
        for r in records {
            assert_eq!(
                r.labels,
                (r.workspace_id == "second").then(|| vec!["Other".into()])
            );
        }
        assert_eq!(
            WorkspaceLabelCatalog::<Value>::open(&registry)
                .unwrap()
                .labels()
                .len(),
            1
        );
    }

    #[test]
    fn prepared_restores_only_label_fields_and_committed_is_cleanup_only() {
        for phase in ["prepared", "committed"] {
            let home = tempfile::tempdir().unwrap();
            let registry = seed(home.path());
            let mut second = registry.list_all().unwrap().remove(0);
            second.workspace_id = "second".into();
            registry.upsert(second).unwrap();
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
                    {"workspaceId":"second","labels":["Before"],"updatedAt":"before"},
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
            assert_eq!(records.len(), 2);
            let second = records.iter().find(|r| r.workspace_id == "second").unwrap();
            assert_eq!(
                second.labels,
                Some(vec![
                    if phase == "prepared" {
                        "Before"
                    } else {
                        "Current"
                    }
                    .to_owned()
                ])
            );
            let first = records.iter().find(|r| r.workspace_id == "w").unwrap();
            assert_eq!(first.title.as_deref(), Some("Independent edit"));
            if phase == "prepared" {
                assert_eq!(first.updated_at, "before");
                assert_eq!(first.labels, None);
            } else {
                assert_eq!(first.updated_at, "current");
                assert_eq!(first.labels, Some(vec!["Current".into()]));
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
