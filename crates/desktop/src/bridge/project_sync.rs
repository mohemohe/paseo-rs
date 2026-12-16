//! A project cursor is valid only alongside the rows it describes.
use super::{
    DirectoryState, ProjectUpdatePayload, SessionInboundMessage, WorkspaceProjectDescriptor,
    new_request_id,
};
use paseo_protocol::{DirectorySyncMode, DirectorySyncRequest, ProjectListResponsePayload};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(super) struct Replica {
    pub(super) rows: BTreeMap<String, WorkspaceProjectDescriptor>,
    pub(super) cursor: Option<(String, u64)>,
    // Sequence-only pushes cannot advance a generation's checkpoint.
    local_seq: BTreeMap<String, u64>,
}

impl DirectoryState {
    pub(super) fn save_projects(&mut self, cache: &mut BTreeMap<String, Replica>) {
        if self.projects.cursor.is_some() {
            cache.insert(self.server_id.clone(), std::mem::take(&mut self.projects));
        }
    }

    pub(super) fn request_projects(&mut self, sync: bool) -> SessionInboundMessage {
        let id = new_request_id();
        self.project_list_request = Some(id.clone());
        self.project_baseline_needed = false;
        let cursor = self.projects.cursor.as_ref();
        paseo_client::project_list_request(
            &id,
            sync.then(|| DirectorySyncRequest {
                generation: cursor.map(|(generation, _)| generation.clone()),
                after_seq: cursor.map(|(_, seq)| *seq),
            }),
        )
    }

    fn upsert_project(&mut self, project: WorkspaceProjectDescriptor) -> bool {
        let mut changed = false;
        for workspace in self
            .workspaces
            .values_mut()
            .filter(|w| w.project_id == project.project_id)
        {
            workspace
                .project_display_name
                .clone_from(&project.project_display_name);
            workspace
                .project_custom_name
                .clone_from(&project.project_custom_name);
            workspace
                .project_custom_icon_revision
                .clone_from(&project.project_custom_icon_revision);
            workspace
                .project_root_path
                .clone_from(&project.project_root_path);
            workspace.project_kind = project.project_kind;
            changed = true;
        }
        self.projects
            .rows
            .insert(project.project_id.clone(), project);
        changed
    }

    pub(super) fn merge_projects(&mut self, payload: ProjectListResponsePayload) -> bool {
        let mut changed = false;
        if !matches!(&payload.sync, Some(sync) if sync.mode == DirectorySyncMode::Changes) {
            let mut missing: BTreeSet<_> = self.projects.rows.keys().cloned().collect();
            for project in &payload.projects {
                missing.remove(&project.project_id);
            }
            for id in missing {
                changed |= self.remove_project(&id);
            }
            self.projects.local_seq.clear();
        }
        for project in payload.projects {
            changed |= self.upsert_project(project);
        }
        self.projects.cursor = payload.sync.map(|sync| {
            for removal in sync.removals {
                changed |= self.remove_project(&removal.id);
            }
            (sync.generation, sync.head_seq)
        });
        // Replay over the committed list. Its head already covers earlier pushes.
        for update in std::mem::take(&mut self.pending_projects) {
            changed |= self.apply_project_update(update).unwrap_or(false);
            if self.project_baseline_needed {
                break;
            }
        }
        changed
    }

    pub(super) fn apply_project_update(&mut self, update: ProjectUpdatePayload) -> Option<bool> {
        let (id, generation, seq) = match &update {
            ProjectUpdatePayload::Upsert {
                project,
                generation,
                seq,
                ..
            } => (&project.project_id, generation, seq.or(project.sync_seq)),
            ProjectUpdatePayload::Remove {
                project_id,
                generation,
                seq,
                ..
            } => (project_id, generation, *seq),
        };
        if let Some((current, _)) = &self.projects.cursor
            && generation.as_ref().is_some_and(|g| g != current)
        {
            self.projects.cursor = None;
            self.project_baseline_needed = true;
            return None;
        }
        if let Some(seq) = seq {
            if self
                .projects
                .cursor
                .as_ref()
                .is_some_and(|(_, head)| seq <= *head)
                || self
                    .projects
                    .local_seq
                    .get(id)
                    .is_some_and(|last| seq <= *last)
                || self
                    .projects
                    .rows
                    .get(id)
                    .and_then(|p| p.sync_seq)
                    .is_some_and(|last| seq <= last)
            {
                return None;
            }
            // Upstream noteLiveCursor accepts gaps, but never seeds a partial collection here.
            if let Some((_, head)) = &mut self.projects.cursor
                && generation.is_some()
            {
                *head = seq;
            } else {
                self.projects.local_seq.insert(id.clone(), seq);
            }
        }
        Some(match update {
            ProjectUpdatePayload::Upsert { project, .. } => self.upsert_project(*project),
            ProjectUpdatePayload::Remove { project_id, .. } => self.remove_project(&project_id),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{DirectorySubscription, SubscribeRequest};
    use serde_json::{Value, json};

    fn directory() -> DirectoryState {
        let subscription = DirectorySubscription::requested(
            "test".into(),
            &SubscribeRequest {
                subscription_id: None,
            },
        );
        DirectoryState::new(subscription.clone(), subscription)
    }

    fn row(id: &str) -> Value {
        json!({"projectId":id,"projectDisplayName":id,"projectRootPath":"/tmp/project","projectKind":"directory"})
    }

    fn page(
        mode: &str,
        head: u64,
        rows: Vec<Value>,
        removals: Value,
    ) -> ProjectListResponsePayload {
        serde_json::from_value(json!({"requestId":"r","projects":rows,
            "sync":{"generation":"g","headSeq":head,"mode":mode,"removals":removals}}))
        .unwrap()
    }

    fn remove(generation: &str, seq: u64) -> ProjectUpdatePayload {
        ProjectUpdatePayload::Remove {
            subscription_id: None,
            project_id: "a".into(),
            generation: Some(generation.into()),
            seq: Some(seq),
        }
    }

    fn request(d: &mut DirectoryState, sync: bool) -> Value {
        serde_json::to_value(d.request_projects(sync)).unwrap()["sync"].clone()
    }

    #[test]
    fn snapshot_changes_empty_head_and_legacy_replacement() {
        let mut d = directory();
        assert_eq!(request(&mut d, true), json!({}));
        d.merge_projects(page("snapshot", 2, vec![row("a"), row("b")], json!([])));
        d.merge_projects(page(
            "changes",
            4,
            vec![row("c")],
            json!([{"id":"b","seq":3}]),
        ));
        assert_eq!(d.projects.rows.keys().collect::<Vec<_>>(), ["a", "c"]);
        d.merge_projects(page("changes", 5, vec![], json!([])));
        assert_eq!(
            request(&mut d, true),
            json!({"generation":"g","afterSeq":5})
        );
        d.merge_projects(page("snapshot", 6, vec![row("c")], json!([])));
        assert_eq!(d.projects.rows.len(), 1);
        assert_eq!(request(&mut d, false), Value::Null);
        d.merge_projects(ProjectListResponsePayload {
            request_id: "r".into(),
            projects: vec![],
            sync: None,
        });
        assert!(d.projects.rows.is_empty());
        assert_eq!(request(&mut d, true), json!({}));
    }

    #[test]
    fn replay_drops_covered_events_and_advances_across_gaps() {
        let mut d = directory();
        d.pending_projects.push(remove("g", 2));
        d.merge_projects(page("snapshot", 2, vec![row("a")], json!([])));
        assert!(d.projects.rows.contains_key("a"));
        d.pending_projects.push(remove("g", 7));
        d.merge_projects(page("changes", 4, vec![], json!([])));
        assert!(d.projects.rows.is_empty());
        let stale = serde_json::from_value(
            json!({"kind":"upsert","project":row("a"),"generation":"g","seq":6}),
        )
        .unwrap();
        assert_eq!(d.apply_project_update(stale), None);
        assert!(d.projects.rows.is_empty());
        assert_eq!(
            request(&mut d, true),
            json!({"generation":"g","afterSeq":7})
        );
    }

    #[test]
    fn new_generation_requires_baseline_even_at_lower_sequence() {
        let mut d = directory();
        d.merge_projects(page("snapshot", 9, vec![row("a")], json!([])));
        assert_eq!(d.apply_project_update(remove("new", 1)), None);
        assert!(d.projects.rows.contains_key("a"));
        assert!(d.project_baseline_needed);
        assert_eq!(request(&mut d, true), json!({}));
    }
}
