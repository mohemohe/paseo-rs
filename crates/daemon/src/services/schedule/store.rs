use paseo_core::write_json_file_atomic;
use paseo_protocol::{ScheduleCadence, ScheduleStatus, ScheduleTarget, StoredSchedule};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::ErrorKind,
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
};
use uuid::Uuid;

type Observer = Box<dyn Fn(&str, Option<&StoredSchedule>) + Send + Sync>;

pub(super) struct Store {
    dir: PathBuf,
    mutations: Mutex<HashMap<String, Weak<Mutex<()>>>>,
    reported_invalid: Mutex<HashSet<PathBuf>>,
    /// Told of every written or deleted schedule, under that schedule's lock.
    observer: std::sync::OnceLock<Observer>,
}

fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(format!(
            "Invalid schedule id: {}",
            serde_json::Value::from(id)
        ));
    }
    Ok(())
}

// Serde checks the wire shape. These additional constraints are part of StoredScheduleSchema.
// Persisted cron expressions may use legacy grammar, so leave parsing to the scheduler.
fn validate(record: &StoredSchedule) -> Result<(), String> {
    validate_id(&record.id)?;
    let valid_agent = |id: &str| id.len() == 36 && Uuid::parse_str(id).is_ok();
    let valid_target = match &record.target {
        ScheduleTarget::Agent { agent_id } => valid_agent(agent_id),
        ScheduleTarget::NewAgent { config } => [
            Some(&config.cwd),
            config.mode_id.as_ref(),
            config.model.as_ref(),
            config.thinking_option_id.as_ref(),
            config.title.as_value(),
        ]
        .into_iter()
        .flatten()
        .all(|v| !v.trim().is_empty()),
    };
    let valid_cadence = match &record.cadence {
        ScheduleCadence::Every { every_ms } => *every_ms > 0,
        ScheduleCadence::Cron {
            expression,
            timezone,
        } => {
            !expression.trim().is_empty()
                && timezone.as_ref().is_none_or(|tz| !tz.trim().is_empty())
        }
    };
    if !valid_target
        || !valid_cadence
        || record.prompt.is_empty()
        || record.max_runs.0 == Some(0)
        || !record
            .runs
            .iter()
            .all(|run| run.agent_id.0.as_deref().is_none_or(valid_agent))
    {
        return Err(format!("Invalid schedule: {}", record.id));
    }
    Ok(())
}

fn parse(bytes: &[u8]) -> Result<StoredSchedule, String> {
    let record = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    validate(&record)?;
    Ok(record)
}

fn target_identity(target: &ScheduleTarget) -> ScheduleTarget {
    let mut identity = target.clone();
    if let ScheduleTarget::NewAgent { config } = &mut identity {
        config.archive_on_finish = None;
    }
    identity
}

impl Store {
    pub(super) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            mutations: Mutex::default(),
            reported_invalid: Mutex::default(),
            observer: Default::default(),
        }
    }

    pub(super) fn observe(
        &self,
        observer: impl Fn(&str, Option<&StoredSchedule>) + Send + Sync + 'static,
    ) {
        if self.observer.set(Box::new(observer)).is_err() {
            return;
        }
        // Read each record again under its lock, so a concurrent write is never undone.
        for record in self.list().unwrap_or_default() {
            let lock = self.mutation_lock(&record.id);
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            self.notify(&record.id, self.get(&record.id).ok().as_ref());
        }
    }

    fn notify(&self, id: &str, record: Option<&StoredSchedule>) {
        if let Some(observer) = self.observer.get() {
            observer(id, record);
        }
    }

    fn path(&self, id: &str) -> Result<PathBuf, String> {
        validate_id(id)?;
        Ok(self.dir.join(format!("{id}.json")))
    }

    fn mutation_lock(&self, id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.mutations.lock().unwrap_or_else(|e| e.into_inner());
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(id.to_owned(), Arc::downgrade(&lock));
        lock
    }

    pub(super) fn list(&self) -> Result<Vec<StoredSchedule>, String> {
        fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let mut records = Vec::new();
        let mut invalid = HashMap::new();
        for entry in fs::read_dir(&self.dir).map_err(|e| e.to_string())? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(%error, "Skipping unreadable schedule directory entry");
                    continue;
                }
            };
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            match entry.file_type() {
                Ok(kind) if !kind.is_file() => continue,
                Ok(_) => {}
                Err(error) => {
                    invalid.insert(path, error.to_string());
                    continue;
                }
            }
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    invalid.insert(path, error.to_string());
                    continue;
                }
            };
            match parse(&bytes) {
                Ok(record) => records.push(record),
                Err(error) => {
                    invalid.insert(path, error);
                }
            }
        }
        // The scheduler polls every second. Report each invalid file once until it recovers.
        {
            let mut reported = self
                .reported_invalid
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (path, error) in &invalid {
                if !reported.contains(path) {
                    tracing::warn!(?path, %error, "Skipping invalid schedule file");
                }
            }
            *reported = invalid.into_keys().collect();
        }
        records.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        Ok(records)
    }

    pub(super) fn get(&self, id: &str) -> Result<StoredSchedule, String> {
        match fs::read(self.path(id)?) {
            Ok(bytes) => parse(&bytes),
            Err(e) if e.kind() == ErrorKind::NotFound => Err(format!("Schedule not found: {id}")),
            Err(e) => Err(e.to_string()),
        }
    }

    pub(super) fn create(&self, mut record: StoredSchedule) -> Result<StoredSchedule, String> {
        fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        loop {
            // The first four bytes of a v4 UUID are entirely random.
            record.id = format!("{:08x}", Uuid::new_v4().as_fields().0);
            let path = self.path(&record.id)?;
            let lock = self.mutation_lock(&record.id);
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if path.try_exists().map_err(|e| e.to_string())? {
                continue;
            }
            validate(&record)?;
            write_json_file_atomic(&path, &record).map_err(|e| e.to_string())?;
            self.notify(&record.id, Some(&record));
            return Ok(record);
        }
    }

    pub(super) fn create_or_replace(
        &self,
        record: StoredSchedule,
        refresh: impl FnOnce(&mut StoredSchedule, StoredSchedule) -> Result<(), String>,
    ) -> Result<StoredSchedule, String> {
        let Some(name) = record.name.0.as_deref() else {
            return self.create(record);
        };
        let target = target_identity(&record.target);
        let matches = |s: &StoredSchedule| {
            s.status != ScheduleStatus::Completed
                && s.name.0.as_deref().map(str::trim) == Some(name)
                && target_identity(&s.target) == target
        };
        // Serialize named MCP creates across lookup and write. The colon keeps
        // this lock distinct from every valid schedule id.
        let lock = self.mutation_lock("mcp:upsert");
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let existing = self
                .list()?
                .into_iter()
                .filter(&matches)
                .min_by_key(|s| s.target != record.target);
            let Some(existing) = existing else {
                return self.create(record);
            };
            // A runner or RPC may have changed the record since the scan.
            let lock = self.mutation_lock(&existing.id);
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let path = self.path(&existing.id)?;
            if !path.try_exists().map_err(|e| e.to_string())? {
                continue;
            }
            let mut current = self.get(&existing.id)?;
            if !matches(&current) {
                continue;
            }
            refresh(&mut current, record)?;
            validate(&current)?;
            write_json_file_atomic(&path, &current).map_err(|e| e.to_string())?;
            self.notify(&current.id, Some(&current));
            return Ok(current);
        }
    }

    pub(super) fn update(
        &self,
        id: &str,
        mutate: impl FnOnce(&mut StoredSchedule) -> Result<(), String>,
    ) -> Result<StoredSchedule, String> {
        let path = self.path(id)?;
        let lock = self.mutation_lock(id);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let original = self.get(id)?;
        let mut record = original.clone();
        mutate(&mut record)?;
        if record.id != id {
            return Err(format!("Schedule update cannot change id: {id}"));
        }
        if record != original {
            validate(&record)?;
            write_json_file_atomic(&path, &record).map_err(|e| e.to_string())?;
            self.notify(id, Some(&record));
        }
        Ok(record)
    }

    pub(super) fn delete(&self, id: &str) -> Result<(), String> {
        let path = self.path(id)?;
        let lock = self.mutation_lock(id);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        match fs::remove_file(path) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.to_string()),
            _ => {
                self.notify(id, None);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    fn record() -> StoredSchedule {
        serde_json::from_value(json!({
            "id": "", "name": null, "prompt": "before",
            "cadence": {"type": "every", "everyMs": 60000},
            "target": {"type": "new-agent", "config": {"provider": "claude", "cwd": "/project"}},
            "status": "active", "createdAt": "2026-01-01T00:00:00.000Z",
            "updatedAt": "2026-01-01T00:00:00.000Z", "nextRunAt": "2026-01-01T00:01:00.000Z",
            "lastRunAt": null, "pausedAt": null, "expiresAt": null, "maxRuns": null, "runs": []
        }))
        .unwrap()
    }

    #[test]
    fn reload_orders_records_and_tracks_invalid_files_until_removed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("schedules");
        let store = Store::new(path.clone());
        let later = store.create(record()).unwrap();
        assert_eq!(later.id.len(), 8);
        assert!(
            later
                .id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        let mut earlier = record();
        earlier.created_at = "2025-12-31T00:00:00.000Z".into();
        let earlier = store.create(earlier).unwrap();
        let reloaded = Store::new(path.clone());
        let expected = vec![earlier, later];
        let mut invalid = record();
        invalid.id = "../outside".into();
        write_json_file_atomic(&path.join("bad.json"), &invalid).unwrap();
        fs::write(path.join("notes.json"), "{broken").unwrap();
        fs::write(path.join("ignore.txt"), "unrelated").unwrap();
        fs::create_dir(path.join("directory.json")).unwrap();
        for _ in 0..2 {
            assert_eq!(reloaded.list().unwrap(), expected);
            assert_eq!(reloaded.reported_invalid.lock().unwrap().len(), 2);
        }
        for id in ["notes", "bad"] {
            assert!(reloaded.get(id).is_err());
            reloaded.delete(id).unwrap();
        }
        assert_eq!(reloaded.list().unwrap(), expected);
        assert!(reloaded.reported_invalid.lock().unwrap().is_empty());
    }

    #[test]
    fn validates_ids_before_access_and_preserves_legacy_ids() {
        let dir = tempdir().unwrap();
        let store = Store::new(dir.path().join("schedules"));
        let outside = dir.path().join("config.json");
        fs::write(&outside, "preserve").unwrap();
        store.list().unwrap();
        for id in [
            "../sibling",
            "../config",
            "a/b",
            "a\\b",
            ".",
            "..",
            "",
            "abc\0def",
            "foo.bar",
        ] {
            let error = format!("Invalid schedule id: {}", json!(id));
            assert_eq!(store.get(id).unwrap_err(), error);
            assert_eq!(store.update(id, |_| panic!()).unwrap_err(), error);
            assert_eq!(store.delete(id).unwrap_err(), error);
        }
        assert_eq!(fs::read_to_string(outside).unwrap(), "preserve");
        for id in [
            "deadbeef",
            "schedule-1",
            "My_schedule_2",
            "00000000-0000-0000-0000-000000000322",
        ] {
            let mut initial = record();
            initial.id = id.into();
            write_json_file_atomic(&store.dir.join(format!("{id}.json")), &initial).unwrap();
            assert_eq!(store.get(id).unwrap(), initial);
            assert!(
                store
                    .update(id, |r| {
                        r.id = "other".into();
                        Ok(())
                    })
                    .is_err()
            );
            let updated = store
                .update(id, |r| {
                    r.prompt = "after".into();
                    Ok(())
                })
                .unwrap();
            assert_eq!(Store::new(store.dir.clone()).get(id).unwrap(), updated);
            store.delete(id).unwrap();
            store.delete(id).unwrap();
            assert_eq!(
                store.update(id, |_| panic!()).unwrap_err(),
                format!("Schedule not found: {id}")
            );
            assert!(store.list().unwrap().is_empty());
        }
    }

    #[test]
    fn concurrent_updates_reread_the_previous_write() {
        let dir = tempdir().unwrap();
        let store = Store::new(dir.path().to_owned());
        let id = store.create(record()).unwrap().id;
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    barrier.wait();
                    store
                        .update(&id, |r| {
                            r.prompt.push('!');
                            Ok(())
                        })
                        .unwrap();
                });
            }
        });
        assert_eq!(store.get(&id).unwrap().prompt, "before!!!!");
    }
}
