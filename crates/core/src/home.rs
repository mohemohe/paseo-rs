use std::env;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

// Shared timestamp support for records persisted under PaseoHome.
pub use time;

/// A resolved Paseo state directory.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct PaseoHome {
    path: PathBuf,
}

impl PaseoHome {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn into_path(self) -> PathBuf {
        self.path
    }

    pub fn config_file(&self) -> PathBuf {
        self.path.join("config.json")
    }

    pub fn pid_file(&self) -> PathBuf {
        self.path.join("paseo.pid")
    }

    pub fn schedules_dir(&self) -> PathBuf {
        self.path.join("schedules")
    }

    pub fn database_file(&self) -> PathBuf {
        self.path.join("paseo.db")
    }
}

impl AsRef<Path> for PaseoHome {
    fn as_ref(&self) -> &Path {
        self.path()
    }
}

impl From<PaseoHome> for PathBuf {
    fn from(value: PaseoHome) -> Self {
        value.into_path()
    }
}

/// Resolve `PASEO_HOME`, defaulting to `~/.paseo`.
///
/// This mirrors the upstream implementation: only an exact `~` or a leading
/// `~/` is expanded, then the result is lexically resolved against the current
/// working directory. Existence of the path is not required and no filesystem
/// canonicalization is performed.
pub fn resolve_paseo_home() -> PaseoHome {
    let value = env::var_os("PASEO_HOME");
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
    resolve_paseo_home_with(value.as_deref(), &home, &cwd)
}

/// Injectable form of [`resolve_paseo_home`]. `paseo_home` is the raw value of
/// the environment variable, or `None` when it is unset.
pub fn resolve_paseo_home_with(
    paseo_home: Option<&OsStr>,
    user_home: &Path,
    current_dir: &Path,
) -> PaseoHome {
    let raw = paseo_home.unwrap_or_else(|| OsStr::new("~/.paseo"));
    let expanded = expand_leading_tilde(raw, user_home);
    PaseoHome::new(resolve_lexically(&expanded, current_dir))
}

fn expand_leading_tilde(input: &OsStr, user_home: &Path) -> PathBuf {
    if input == OsStr::new("~") {
        return user_home.to_path_buf();
    }

    let text = input.to_string_lossy();
    if let Some(rest) = text.strip_prefix("~/") {
        return user_home.join(tilde_remainder_as_relative(rest));
    }
    PathBuf::from(input)
}

fn tilde_remainder_as_relative(rest: &str) -> PathBuf {
    let mut relative = PathBuf::new();
    for component in Path::new(rest).components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::ParentDir => relative.push(".."),
            Component::Normal(part) => relative.push(part),
        }
    }
    relative
}

fn resolve_lexically(input: &Path, current_dir: &Path) -> PathBuf {
    let combined = if input.as_os_str().is_empty() {
        current_dir.to_path_buf()
    } else if input.is_absolute() {
        input.to_path_buf()
    } else {
        current_dir.join(input)
    };
    normalize_absolute_lexically(&combined)
}

fn normalize_absolute_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }

    if normalized.as_os_str().is_empty() {
        if path.is_absolute() {
            PathBuf::from("/")
        } else {
            PathBuf::from(".")
        }
    } else {
        normalized
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn expands_only_upstream_leading_tilde_forms() {
        let home = Path::new("/Users/example");
        let cwd = Path::new("/work/current");
        assert_eq!(
            resolve_paseo_home_with(Some(OsStr::new("~")), home, cwd).path(),
            Path::new("/Users/example")
        );
        assert_eq!(
            resolve_paseo_home_with(Some(OsStr::new("~/state")), home, cwd).path(),
            Path::new("/Users/example/state")
        );
        assert_eq!(
            resolve_paseo_home_with(Some(OsStr::new("~//state")), home, cwd).path(),
            Path::new("/Users/example/state")
        );
        assert_eq!(
            resolve_paseo_home_with(Some(OsStr::new("~other/state")), home, cwd).path(),
            Path::new("/work/current/~other/state")
        );
    }

    #[test]
    fn resolves_default_relative_and_dot_segments_without_touching_the_filesystem() {
        let home = Path::new("/Users/example");
        let cwd = Path::new("/work/current");
        assert_eq!(
            resolve_paseo_home_with(None, home, cwd).path(),
            Path::new("/Users/example/.paseo")
        );
        assert_eq!(
            resolve_paseo_home_with(Some(OsStr::new("../state/./x")), home, cwd).path(),
            Path::new("/work/state/x")
        );
        assert_eq!(
            resolve_paseo_home_with(Some(OsStr::new("")), home, cwd).path(),
            cwd
        );
    }
}
