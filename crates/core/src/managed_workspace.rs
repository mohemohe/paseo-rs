//! The directories of workspaces without a project: `<PASEO_HOME>/workspaces/<workspace id>`
//! (upstream `utils/managed-workspace.ts`).

use crate::paths::get_realpath_aware_relative_path;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

const DIRECTORY: &str = "workspaces";

fn is_managed_id(id: &str) -> bool {
    id.strip_prefix("wks_").is_some_and(|hex| {
        hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn root(paseo_home: &Path) -> PathBuf {
    paseo_home.join(DIRECTORY)
}

pub fn directory(paseo_home: &Path, workspace_id: &str) -> io::Result<PathBuf> {
    if !is_managed_id(workspace_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid managed workspace id: {workspace_id}"),
        ));
    }
    Ok(root(paseo_home).join(workspace_id))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The whole directory of a workspace.
    Root,
    /// Somewhere below one.
    Inside,
}

pub fn scope(paseo_home: &Path, cwd: &str) -> Option<Scope> {
    let relative = get_realpath_aware_relative_path(&root(paseo_home).to_string_lossy(), cwd)?;
    let segments = relative
        .split(['/', '\\'])
        .filter(|segment| !segment.is_empty())
        .count();
    match segments {
        0 => None,
        1 => Some(Scope::Root),
        _ => Some(Scope::Inside),
    }
}

/// The directory Paseo may delete or create again for a workspace. A symlink could point
/// anywhere, so it is not one.
pub fn owned_root<'a>(paseo_home: &Path, cwd: &'a str) -> Option<&'a Path> {
    if scope(paseo_home, cwd) != Some(Scope::Root) {
        return None;
    }
    let path = Path::new(cwd);
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_symlink() => None,
        Ok(_) => Some(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(path),
        Err(_) => None,
    }
}

/// The managed directory that `cwd` is in, above which it has no repository.
pub fn git_boundary(cwd: &Path) -> Option<&Path> {
    cwd.ancestors().find(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_managed_id)
            && path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == DIRECTORY)
    })
}

/// `GIT_CEILING_DIRECTORIES` for a command in `cwd`. Without it, a managed directory would take
/// a repository that contains `PASEO_HOME` for its own.
pub fn git_ceiling(cwd: &Path) -> Option<OsString> {
    let parent = git_boundary(cwd)?.parent()?;
    let mut paths: Vec<PathBuf> = std::env::var_os("GIT_CEILING_DIRECTORIES")
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default();
    paths.push(parent.to_owned());
    paths.extend(parent.canonicalize());
    std::env::join_paths(paths).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_real_directory_is_owned() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        assert!(directory(home, "../escape").is_err());
        let managed = directory(home, "wks_0123456789abcdef").unwrap();
        let path = managed.to_str().unwrap();
        assert_eq!(owned_root(home, path), Some(managed.as_path()));
        std::fs::create_dir_all(managed.join("sub")).unwrap();
        assert_eq!(owned_root(home, path), Some(managed.as_path()));
        assert_eq!(
            scope(home, managed.join("sub").to_str().unwrap()),
            Some(Scope::Inside)
        );
        assert_eq!(scope(home, home.join(DIRECTORY).to_str().unwrap()), None);
        assert_eq!(scope(home, home.to_str().unwrap()), None);
        #[cfg(unix)]
        {
            let link = directory(home, "wks_fedcba9876543210").unwrap();
            std::os::unix::fs::symlink(home, &link).unwrap();
            assert_eq!(owned_root(home, link.to_str().unwrap()), None);
        }
    }

    #[test]
    fn git_discovery_stops_at_the_managed_directory() {
        let home = tempfile::tempdir().unwrap();
        let managed = directory(home.path(), "wks_0123456789abcdef").unwrap();
        std::fs::create_dir_all(managed.join("sub")).unwrap();
        let run = |cwd: &Path| {
            let mut command = std::process::Command::new("git");
            command
                .args(["rev-parse", "--show-toplevel"])
                .current_dir(cwd);
            crate::bounded_command::run_bounded_capturing_output(
                &mut command,
                None,
                std::time::Duration::from_secs(30),
            )
            .unwrap()
            .status
            .success()
        };
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(home.path())
            .status()
            .unwrap();
        assert!(init.success());
        assert!(run(home.path()));
        assert!(!run(&managed));
        assert!(!run(&managed.join("sub")));
        assert_eq!(git_ceiling(home.path()), None);
    }
}
