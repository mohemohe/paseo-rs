//! One preference file that every window of the app reads and writes.

use rune::Waker;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

/// The files that a window has open, so that a window opened later joins them.
static OPEN: Mutex<Option<HashMap<PathBuf, Weak<SharedFile>>>> = Mutex::new(None);

struct SharedFile {
    path: PathBuf,
    content: Mutex<Content>,
    windows: Mutex<Windows>,
}

struct Content {
    values: Map<String, Value>,
    corrupt: bool,
    revision: u64,
}

#[derive(Default)]
struct Windows {
    last: u64,
    wakers: HashMap<u64, Waker>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One window's use of the file.
pub(super) struct Link {
    file: Arc<SharedFile>,
    window: u64,
    seen: u64,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Link({})", self.file.path.display())
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        lock(&self.file.windows).wakers.remove(&self.window);
    }
}

impl Link {
    /// Joins the windows that use the file, with what it holds and whether that is unreadable.
    pub(super) fn open(
        path: &Path,
        read: impl FnOnce() -> (Map<String, Value>, bool),
    ) -> (Self, Map<String, Value>, bool) {
        let mut open = lock(&OPEN);
        let open = open.get_or_insert_default();
        open.retain(|_, file| file.strong_count() > 0);
        let file = open.get(path).and_then(Weak::upgrade).unwrap_or_else(|| {
            let (values, corrupt) = read();
            let file = Arc::new(SharedFile {
                path: path.to_owned(),
                content: Mutex::new(Content {
                    values,
                    corrupt,
                    revision: 0,
                }),
                windows: Mutex::default(),
            });
            open.insert(path.to_owned(), Arc::downgrade(&file));
            file
        });
        let window = {
            let mut windows = lock(&file.windows);
            windows.last += 1;
            windows.last
        };
        let content = lock(&file.content);
        let (values, corrupt, seen) = (content.values.clone(), content.corrupt, content.revision);
        drop(content);
        (Self { file, window, seen }, values, corrupt)
    }

    /// Wakes this window when another one changes something.
    pub(super) fn set_waker(&self, waker: Waker) {
        lock(&self.file.windows).wakers.insert(self.window, waker);
    }

    /// Changes one key and leaves what other windows wrote under the others.
    pub(super) fn write(&mut self, key: &str, value: Option<Value>) -> io::Result<()> {
        let mut content = lock(&self.file.content);
        let before = match value {
            Some(value) => content.values.insert(key.to_owned(), value),
            None => content.values.remove(key),
        };
        if let Err(error) = paseo_core::write_json_file_atomic(&self.file.path, &content.values) {
            match before {
                Some(before) => content.values.insert(key.to_owned(), before),
                None => content.values.remove(key),
            };
            return Err(error);
        }
        content.corrupt = false;
        if self.seen == content.revision {
            self.seen += 1;
        }
        content.revision += 1;
        drop(content);
        let wakers: Vec<Waker> = lock(&self.file.windows)
            .wakers
            .iter()
            .filter(|(window, _)| **window != self.window)
            .map(|(_, waker)| waker.clone())
            .collect();
        for waker in wakers {
            waker();
        }
        Ok(())
    }

    /// What the file holds if another window changed it since this one looked.
    pub(super) fn changed(&mut self) -> Option<Map<String, Value>> {
        let content = lock(&self.file.content);
        if self.seen == content.revision {
            return None;
        }
        self.seen = content.revision;
        Some(content.values.clone())
    }
}
