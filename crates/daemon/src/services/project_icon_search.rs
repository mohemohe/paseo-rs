//! Upstream project-icon.ts search order, with a shared traversal budget.
use std::{
    fs,
    path::{Path, PathBuf},
};

const PATTERNS: &[&str] = &[
    "favicon.svg",
    "favicon.png",
    "favicon-*.svg",
    "favicon-*.png",
    "favico.svg",
    "favico.png",
    "icon.svg",
    "icon.png",
    "app-icon.svg",
    "app-icon.png",
    "apple-touch-icon.png",
    "apple-touch-icon-*.png",
    "icon-*.png",
    "android-chrome-*.png",
    "safari-pinned-tab.svg",
    "mstile-*.png",
    "logo.svg",
    "logo.png",
    "favicon.ico",
    "favico.ico",
];
const PRIORITY: &[&str] = &["public", "static", "priv/static", "assets", "images", "img"];
const IGNORED: &[&str] = &[
    ".git",
    "node_modules",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".output",
    "coverage",
    ".cache",
    "vendor",
    "src",
    "lib",
    "test",
    "tests",
    "__tests__",
];

struct Search {
    home: PathBuf,
    dirs: usize,
    entries: usize,
}

impl Search {
    fn list(&mut self, dir: &Path) -> Vec<fs::DirEntry> {
        if self.dirs == 0 || self.entries == 0 || dir.starts_with(&self.home) {
            return Vec::new();
        }
        self.dirs -= 1;
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut entries: Vec<_> = entries.take(self.entries).flatten().collect();
        self.entries -= entries.len();
        entries.sort_by_key(|e| e.file_name());
        entries
    }

    fn scan(&mut self, dir: &Path, depth: usize) -> Option<PathBuf> {
        let entries = self.list(dir);
        let mut candidates = Vec::new();
        let mut children = Vec::new();
        for entry in entries {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if kind.is_dir() && depth > 0 && !IGNORED.contains(&name) {
                children.push(entry.path());
            } else if kind.is_file()
                && let Some(rank) =
                    PATTERNS
                        .iter()
                        .position(|pattern| match pattern.split_once('*') {
                            Some((prefix, suffix)) => {
                                name.starts_with(prefix) && name.ends_with(suffix)
                            }
                            None => name == *pattern,
                        })
            {
                candidates.push((rank, entry.path()));
            }
        }
        candidates
            .into_iter()
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, path)| path)
            .or_else(|| {
                children
                    .into_iter()
                    .find_map(|child| self.scan(&child, depth - 1))
            })
    }

    fn priority(&mut self, base: &Path) -> Option<PathBuf> {
        PRIORITY.iter().find_map(|name| {
            let dir = base.join(name).canonicalize().ok()?;
            if !dir.starts_with(base) {
                return None;
            }
            self.scan(&dir, 2)
        })
    }
}

pub(super) fn find(home: &Path, root: &Path) -> Option<PathBuf> {
    let root = root.canonicalize().ok()?;
    let mut search = Search {
        home: home.canonicalize().ok()?,
        dirs: 256,
        entries: 8192,
    };
    if root.starts_with(&search.home) {
        return None;
    }
    if let Some(icon) = search.priority(&root) {
        return Some(icon);
    }
    for name in ["packages", "apps"] {
        let dir = root.join(name);
        if dir.is_symlink() {
            continue;
        }
        for entry in search.list(&dir) {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let package = entry.path();
            if let Some(icon) = search
                .priority(&package)
                .or_else(|| search.scan(&package, 0))
            {
                return Some(icon);
            }
        }
    }
    search.scan(&root, 0)
}
