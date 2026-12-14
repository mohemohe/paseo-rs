//! Daemon-wide latest-state cursors for the agent, workspace and project directories.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;

use paseo_protocol::{
    AgentDirectoryResponseEntry, DirectorySyncMetadata, DirectorySyncMode, DirectorySyncReason,
    DirectorySyncRemoval, DirectorySyncRequest, WorkspaceDescriptor, WorkspaceProjectDescriptor,
};

const MAX_TOMBSTONES: usize = 5_000;

pub(super) struct DirectorySync {
    generation: String,
    // Serialize full storage reads with publications so an older snapshot
    // cannot overwrite a mutation sequenced during the read.
    pub agents: tokio::sync::Mutex<VersionedCollection<AgentDirectoryResponseEntry>>,
    pub workspaces: Mutex<VersionedCollection<WorkspaceDescriptor>>,
    pub projects: Mutex<VersionedCollection<WorkspaceProjectDescriptor>>,
}

impl DirectorySync {
    pub fn new() -> Self {
        Self {
            generation: uuid::Uuid::new_v4().to_string(),
            agents: tokio::sync::Mutex::new(VersionedCollection::new(|row| &row.agent.id)),
            workspaces: Mutex::new(VersionedCollection::new(|row| &row.id)),
            projects: Mutex::new(VersionedCollection::new(|row| &row.project_id)),
        }
    }

    // The workspace protocol admits only boolean visibility. Both views share
    // the same head and sequence numbers, but cannot resume each other's cursor.
    pub fn generation(&self, include_background: bool) -> String {
        if include_background {
            format!("{}:background", self.generation)
        } else {
            self.generation.clone()
        }
    }
}

struct Version<T> {
    first_seq: u64,
    seq: u64,
    value: T,
}

pub(super) struct VersionedCollection<T> {
    id: fn(&T) -> &str,
    values: HashMap<String, Version<T>>,
    tombstones: VecDeque<DirectorySyncRemoval>,
    expired_through: u64,
    head: u64,
}

impl<T: Clone + PartialEq> VersionedCollection<T> {
    fn new(id: fn(&T) -> &str) -> Self {
        Self {
            id,
            values: HashMap::new(),
            tombstones: VecDeque::new(),
            expired_through: 0,
            head: 0,
        }
    }

    pub fn replace(&mut self, value: &T) -> u64 {
        let id = (self.id)(value);
        // The unsequenced descriptor itself is a lossless fingerprint. Only
        // copies returned to clients get syncSeq, never the stored value.
        if let Some(previous) = self.values.get_mut(id) {
            if previous.value != *value {
                self.head += 1;
                previous.seq = self.head;
                previous.value.clone_from(value);
            }
            return previous.seq;
        }
        self.head += 1;
        self.tombstones.retain(|entry| entry.id != id);
        self.values.insert(
            id.to_owned(),
            Version {
                first_seq: self.head,
                seq: self.head,
                value: value.clone(),
            },
        );
        self.head
    }

    fn remove(&mut self, id: &str) -> Option<u64> {
        if self.values.remove(id).is_none() {
            return self
                .tombstones
                .iter()
                .find(|entry| entry.id == id)
                .map(|entry| entry.seq);
        }
        Some(self.record_removal(id))
    }

    // A successful registry deletion can be the first observation of an
    // existing row after daemon startup. Its outbound frame still needs a seq.
    pub fn published_removal(&mut self, id: &str) -> u64 {
        self.remove(id).unwrap_or_else(|| self.record_removal(id))
    }

    pub fn republish(&mut self, id: &str) -> u64 {
        if let Some(value) = self.values.get_mut(id) {
            self.head += 1;
            value.seq = self.head;
            return self.head;
        }
        self.tombstones.retain(|entry| entry.id != id);
        self.record_removal(id)
    }

    fn record_removal(&mut self, id: &str) -> u64 {
        self.head += 1;
        self.tombstones.push_back(DirectorySyncRemoval {
            id: id.to_owned(),
            seq: self.head,
        });
        if self.tombstones.len() > MAX_TOMBSTONES {
            self.expired_through = self.tombstones.pop_front().unwrap().seq;
        }
        self.head
    }

    fn replace_all(&mut self, snapshot: &[T]) {
        let mut retained = HashSet::with_capacity(snapshot.len());
        for value in snapshot {
            retained.insert((self.id)(value));
            self.replace(value);
        }
        // JS Map iterates missing keys in original insertion order.
        let mut missing: Vec<_> = self
            .values
            .iter()
            .filter(|(id, _)| !retained.contains(id.as_str()))
            .map(|(id, version)| (version.first_seq, id.clone()))
            .collect();
        missing.sort_unstable_by_key(|(first, _)| *first);
        for (_, id) in missing {
            self.remove(&id);
        }
    }

    pub fn synchronize(
        &mut self,
        snapshot: &[T],
        cursor: &DirectorySyncRequest,
        generation: String,
        stamp: impl Fn(&mut T, u64),
    ) -> (Vec<T>, DirectorySyncMetadata) {
        self.replace_all(snapshot);
        let reason = match (cursor.generation.as_deref(), cursor.after_seq) {
            (Some(previous), _) if previous != generation => {
                Some(DirectorySyncReason::GenerationChanged)
            }
            (None, _) | (_, None) => Some(DirectorySyncReason::NoCursor),
            (_, Some(seq)) if seq < self.expired_through || seq > self.head => {
                Some(DirectorySyncReason::CursorExpired)
            }
            _ => None,
        };
        let mut metadata = DirectorySyncMetadata {
            generation,
            head_seq: self.head,
            mode: DirectorySyncMode::Snapshot,
            reason,
            removals: Vec::new(),
        };
        let mut after = 0;
        if reason.is_none() {
            after = cursor.after_seq.unwrap();
            metadata.mode = DirectorySyncMode::Changes;
            metadata.removals = self
                .tombstones
                .iter()
                .filter(|entry| entry.seq > after)
                .cloned()
                .collect();
        }
        let mut versions: Vec<_> = self
            .values
            .values()
            .filter(|entry| entry.seq > after)
            .collect();
        versions.sort_unstable_by_key(|entry| entry.seq);
        let entries = versions
            .into_iter()
            .map(|entry| {
                let mut value = entry.value.clone();
                stamp(&mut value, entry.seq);
                value
            })
            .collect();
        (entries, metadata)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Row = (&'static str, &'static str, u64);

    fn collection() -> VersionedCollection<Row> {
        VersionedCollection::new(|row| row.0)
    }

    fn cursor(after_seq: u64) -> DirectorySyncRequest {
        DirectorySyncRequest {
            generation: Some("current".into()),
            after_seq: Some(after_seq),
        }
    }

    fn read(
        collection: &mut VersionedCollection<Row>,
        rows: &[Row],
        cursor: DirectorySyncRequest,
    ) -> (Vec<Row>, DirectorySyncMetadata) {
        collection.synchronize(rows, &cursor, "current".into(), |row, seq| row.2 = seq)
    }

    #[test]
    fn snapshot_reasons_and_generation_precedence() {
        let mut collection = collection();
        let rows = [("one", "first", 0)];
        for (generation, after_seq, reason) in [
            (None, None, DirectorySyncReason::NoCursor),
            (None, Some(1), DirectorySyncReason::NoCursor),
            (Some("current"), None, DirectorySyncReason::NoCursor),
            (
                Some("old"),
                Some(20),
                DirectorySyncReason::GenerationChanged,
            ),
            (Some("current"), Some(2), DirectorySyncReason::CursorExpired),
        ] {
            let (values, sync) = read(
                &mut collection,
                &rows,
                DirectorySyncRequest {
                    generation: generation.map(str::to_owned),
                    after_seq,
                },
            );
            assert_eq!(values, [("one", "first", 1)]);
            assert_eq!(sync.mode, DirectorySyncMode::Snapshot);
            assert_eq!(sync.reason, Some(reason));
            assert_eq!(sync.head_seq, 1);
            assert!(sync.removals.is_empty());
        }
    }

    #[test]
    fn repeated_observations_and_replacements_return_only_the_latest_value() {
        let mut collection = collection();
        let first = ("one", "first", 0);
        let last = ("one", "latest", 0);
        let other = ("two", "other", 0);
        assert_eq!(collection.replace(&first), 1);
        assert_eq!(collection.replace(&first), 1);
        collection.replace(&("one", "second", 0));
        collection.replace(&last);
        collection.replace(&other);
        let (values, sync) = read(&mut collection, &[other, last], cursor(1));
        assert_eq!(values, [("one", "latest", 3), ("two", "other", 4)]);
        assert_eq!(sync.head_seq, 4);
        assert_eq!(sync.mode, DirectorySyncMode::Changes);
        assert_eq!(sync.reason, None);
        assert!(sync.removals.is_empty());
        assert!(
            read(&mut collection, &[last, other], cursor(4))
                .0
                .is_empty()
        );
    }

    #[test]
    fn removals_are_ordered_idempotent_and_superseded_by_recreation() {
        let mut collection = collection();
        let row = ("one", "first", 0);
        collection.replace(&row);
        collection.replace(&("two", "second", 0));
        assert_eq!(collection.remove("unknown"), None);
        assert_eq!(collection.remove("two"), Some(3));
        assert_eq!(collection.remove("two"), Some(3));
        let (values, sync) = read(&mut collection, &[], cursor(2));
        assert!(values.is_empty());
        assert_eq!(
            sync.removals,
            [
                DirectorySyncRemoval {
                    id: "two".into(),
                    seq: 3
                },
                DirectorySyncRemoval {
                    id: "one".into(),
                    seq: 4
                },
            ]
        );
        let (values, sync) = read(&mut collection, &[row], cursor(3));
        assert_eq!(values, [("one", "first", 5)]);
        assert!(sync.removals.is_empty());
    }

    #[test]
    fn only_cursors_before_the_last_evicted_tombstone_expire() {
        let mut collection = VersionedCollection::new(String::as_str);
        let rows: Vec<_> = (0..=MAX_TOMBSTONES).map(|i| i.to_string()).collect();
        collection.replace_all(&rows);
        let head = collection.head;
        let (_, expired) = collection.synchronize(&[], &cursor(head), "current".into(), |_, _| {});
        assert_eq!(expired.reason, Some(DirectorySyncReason::CursorExpired));
        assert!(expired.removals.is_empty());
        let (_, valid) =
            collection.synchronize(&[], &cursor(head + 1), "current".into(), |_, _| {});
        assert_eq!(valid.mode, DirectorySyncMode::Changes);
        assert_eq!(valid.removals.len(), MAX_TOMBSTONES);
        assert_eq!(valid.removals[0].seq, head + 2);
    }
}
