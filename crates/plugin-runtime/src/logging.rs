use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_LOG_CAPACITY: usize = 500;
pub const MAX_LOG_BYTES: usize = 256 * 1024;
pub const MAX_LOG_MESSAGE_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PluginLogStream {
    Stdout,
    Stderr,
    Runtime,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginLogEntry {
    pub sequence: u64,
    pub timestamp_ms: u64,
    pub stream: PluginLogStream,
    pub message: String,
}

/// Bounded in-memory log tail shared by the owner thread. It contains only
/// owned strings and never contains Boa values.
#[derive(Debug, Default)]
struct LogTail {
    entries: VecDeque<PluginLogEntry>,
    bytes: usize,
}

#[derive(Clone, Debug)]
pub struct PluginLogStore {
    tail: Arc<Mutex<LogTail>>,
    capacity: usize,
}

impl Default for PluginLogStore {
    fn default() -> Self {
        Self::new(DEFAULT_LOG_CAPACITY)
    }
}

impl PluginLogStore {
    pub fn new(capacity: usize) -> Self {
        Self {
            tail: Arc::new(Mutex::new(LogTail::default())),
            capacity: capacity.max(1),
        }
    }

    pub fn push(&self, entry: PluginLogEntry) {
        let mut entry = entry;
        entry.message = bound_message(entry.message);
        let mut tail = self.tail.lock().expect("plugin log store poisoned");
        tail.bytes += entry.message.len();
        tail.entries.push_back(entry);
        while tail.entries.len() > self.capacity || tail.bytes > MAX_LOG_BYTES {
            let Some(removed) = tail.entries.pop_front() else {
                break;
            };
            tail.bytes = tail.bytes.saturating_sub(removed.message.len());
        }
    }

    pub fn snapshot(&self) -> Vec<PluginLogEntry> {
        self.tail
            .lock()
            .expect("plugin log store poisoned")
            .entries
            .iter()
            .cloned()
            .collect()
    }

    pub fn clear(&self) {
        let mut tail = self.tail.lock().expect("plugin log store poisoned");
        tail.entries.clear();
        tail.bytes = 0;
    }
}

type LogHandler = dyn Fn(PluginLogEntry) + Send + Sync;

/// Thread-safe owned log emitter. Sequence numbers are assigned before the
/// backend sees an entry, so process events and in-memory snapshots share one
/// ordering.
#[derive(Clone)]
pub struct PluginLogSink {
    next_sequence: Arc<AtomicU64>,
    handler: Arc<LogHandler>,
}

impl PluginLogSink {
    pub fn memory(store: PluginLogStore) -> Self {
        Self::from_handler(move |entry| store.push(entry))
    }

    pub fn from_handler(handler: impl Fn(PluginLogEntry) + Send + Sync + 'static) -> Self {
        Self {
            next_sequence: Arc::new(AtomicU64::new(1)),
            handler: Arc::new(handler),
        }
    }

    pub fn emit(&self, stream: PluginLogStream, message: impl Into<String>) {
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| {
                duration.as_millis().min(u128::from(u64::MAX)) as u64
            });
        let entry = PluginLogEntry {
            sequence: self.next_sequence.fetch_add(1, Ordering::Relaxed),
            timestamp_ms,
            stream,
            message: bound_message(message.into()),
        };
        (self.handler)(entry);
    }
}

fn bound_message(message: String) -> String {
    if message.len() <= MAX_LOG_MESSAGE_BYTES {
        return message;
    }
    let mut end = MAX_LOG_MESSAGE_BYTES;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_LOG_MESSAGE_BYTES, PluginLogEntry, PluginLogStore, PluginLogStream, bound_message,
    };

    #[test]
    fn truncation_preserves_utf8_boundaries() {
        let mut message = "x".repeat(MAX_LOG_MESSAGE_BYTES - 1);
        message.push('\u{1f4a3}');

        let bounded = bound_message(message);

        assert_eq!(bounded.len(), MAX_LOG_MESSAGE_BYTES - 1);
        assert!(bounded.bytes().all(|byte| byte == b'x'));
    }

    #[test]
    fn store_does_not_retain_oversized_allocation_after_truncation() {
        const MAX_REASONABLE_CAPACITY_SLACK: usize = 64;

        let store = PluginLogStore::default();
        store.push(PluginLogEntry {
            sequence: 1,
            timestamp_ms: 0,
            stream: PluginLogStream::Stdout,
            message: "x".repeat(MAX_LOG_MESSAGE_BYTES * 4),
        });

        let tail = store.tail.lock().expect("plugin log store poisoned");
        assert_eq!(tail.entries.len(), 1);
        assert_eq!(tail.bytes, MAX_LOG_MESSAGE_BYTES);
        let message = &tail.entries[0].message;
        assert_eq!(message.len(), MAX_LOG_MESSAGE_BYTES);
        let slack = message.capacity() - message.len();
        assert!(
            slack <= MAX_REASONABLE_CAPACITY_SLACK,
            "truncated log message retained {slack} bytes of capacity slack"
        );
    }
}
