//! The end of each agent's timeline as it was last shown, kept on disk so that opening the agent
//! after a restart draws it while the host is still read (upstream `runtime/replica-cache`).
//! Everything here is best effort: an unreadable file is one read from the host.

use std::fs;
use std::path::{Path, PathBuf};

use paseo_protocol::AgentTimelineCursor;
use serde::{Deserialize, Serialize};

use crate::preferences::PreferenceStore;
use crate::timeline::TimelineEntry;

/// Rows kept per agent (upstream `MAX_TIMELINE_ITEMS`).
const ROWS: usize = 50;
/// Agents kept per host.
const AGENTS: usize = 200;
/// A bigger file would take longer to read than the host takes to answer.
const MAX_BYTES: usize = 2 * 1024 * 1024;
/// Bumped when stored rows of the previous version must not be drawn.
const VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedTimeline {
    pub(crate) version: u32,
    pub agent_id: String,
    /// Where the oldest row starts, and whether the host has rows before it.
    pub start_cursor: AgentTimelineCursor,
    pub has_older: bool,
    /// The newest stream seq the rows stand for.
    pub end: u64,
    pub entries: Vec<TimelineEntry>,
    /// Where the current provider's part of the conversation starts.
    pub active_segment_start_seq: Option<u64>,
}

impl SavedTimeline {
    /// The end of `rows`, whose contiguous part starts at `start`.
    pub fn new(
        agent_id: &str,
        rows: &[TimelineEntry],
        start: &AgentTimelineCursor,
        has_older: bool,
    ) -> Self {
        let kept = |row: &&TimelineEntry| {
            row.position
                .as_ref()
                .is_some_and(|at| at.epoch == start.epoch && at.seq >= start.seq)
        };
        let mut entries: Vec<TimelineEntry> =
            rows.iter().rev().filter(kept).take(ROWS).cloned().collect();
        entries.reverse();
        let cut = rows.iter().filter(kept).nth(ROWS).is_some();
        let first = entries.first().and_then(|row| row.position.as_ref());
        Self {
            version: VERSION,
            agent_id: agent_id.to_owned(),
            start_cursor: AgentTimelineCursor {
                epoch: start.epoch.clone(),
                seq: first.filter(|_| cut).map_or(start.seq, |at| at.seq),
            },
            has_older: has_older || cut,
            end: entries
                .iter()
                .filter_map(|row| Some(row.position.as_ref()?.span().1))
                .max()
                .unwrap_or(0),
            entries,
            active_segment_start_seq: None,
        }
    }
}

/// Hex keeps opaque ids in one path component on case-insensitive volumes.
fn encoded(id: &str) -> String {
    id.bytes().map(|b| format!("{b:02x}")).collect()
}

pub fn directory(home: &Path, server_id: &str) -> PathBuf {
    PreferenceStore::cache_dir(home)
        .join("timelines")
        .join(encoded(server_id))
}

fn file(directory: &Path, agent_id: &str) -> PathBuf {
    directory.join(format!("{}.json", encoded(agent_id)))
}

pub(crate) fn load(directory: &Path, agent_id: &str) -> Option<SavedTimeline> {
    let saved: SavedTimeline =
        serde_json::from_slice(&fs::read(file(directory, agent_id)).ok()?).ok()?;
    let usable = saved.version == VERSION && saved.agent_id == agent_id;
    (usable && !saved.entries.is_empty()).then_some(saved)
}

pub(crate) fn forget(directory: &Path, agent_id: &str) {
    let _ = fs::remove_file(file(directory, agent_id));
}

/// Writes one agent's rows, or removes the file when there are none worth keeping.
pub(crate) fn save(directory: &Path, saved: &SavedTimeline) {
    let json = serde_json::to_vec(saved).unwrap_or_default();
    if saved.entries.is_empty() || json.is_empty() || json.len() > MAX_BYTES {
        forget(directory, &saved.agent_id);
        return;
    }
    let path = file(directory, &saved.agent_id);
    let added = !path.exists();
    if paseo_core::write_private_file_atomic(&path, json).is_ok() && added {
        prune(directory);
    }
}

/// Removes the files saved longest ago.
fn prune(directory: &Path) {
    let Ok(files) = fs::read_dir(directory) else {
        return;
    };
    let mut files: Vec<_> = files
        .flatten()
        .filter_map(|file| Some((file.metadata().ok()?.modified().ok()?, file.path())))
        .collect();
    files.sort_unstable();
    let extra = files.len().saturating_sub(AGENTS);
    for (_, path) in files.into_iter().take(extra) {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::{TimelineKind, TimelinePosition};

    fn row(seq: u64, seq_end: u64) -> TimelineEntry {
        TimelineEntry {
            id: format!("row-{seq}"),
            kind: TimelineKind::Assistant,
            body: format!("body {seq}"),
            position: Some(Box::new(TimelinePosition {
                epoch: "e".into(),
                seq,
                seq_end,
                covers: vec![(seq, seq_end)],
            })),
            ..Default::default()
        }
    }

    fn start(seq: u64) -> AgentTimelineCursor {
        AgentTimelineCursor {
            epoch: "e".into(),
            seq,
        }
    }

    #[test]
    fn the_newest_contiguous_rows_come_back() {
        let home = tempfile::tempdir().unwrap();
        let directory = directory(home.path(), "srv/1");
        // Row 1 was jumped to; rows between it and 10 were never read.
        let mut rows = vec![row(1, 1), row(10, 12), row(11, 11)];
        rows.push(TimelineEntry {
            id: "local".into(),
            ..Default::default()
        });
        let saved = SavedTimeline::new("agent", &rows, &start(10), true);
        assert_eq!(saved.entries, rows[1..3]);
        assert_eq!((saved.start_cursor.seq, saved.end), (10, 12));
        save(&directory, &saved);
        assert_eq!(load(&directory, "agent"), Some(saved));
        assert_eq!(load(&directory, "other"), None);
        // Nothing is left once a rewind retired every row.
        save(
            &directory,
            &SavedTimeline::new("agent", &[], &start(1), false),
        );
        assert_eq!(load(&directory, "agent"), None);
    }

    #[test]
    fn a_long_timeline_keeps_its_end_and_says_there_is_more() {
        let rows: Vec<_> = (1..=80).map(|seq| row(seq, seq)).collect();
        let saved = SavedTimeline::new("agent", &rows, &start(1), false);
        assert_eq!(saved.entries.len(), ROWS);
        assert_eq!((saved.start_cursor.seq, saved.end), (31, 80));
        assert!(saved.has_older);
    }
}
