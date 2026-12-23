//! Replacing the unpacked Linux or Windows archive this app runs from with a published release.
//!
//! The archives are not signed, so the digest in the release feed is what is trusted. Files
//! are replaced one by one: other files in the folder, and running processes, keep theirs.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use super::Download;
use super::install::{check_digest, fetch, remove, run};

/// Beside the app, so that installing only renames files.
const UPDATES: &str = ".paseo-update";

/// What `scripts/build-linux-release.sh` and `scripts/build-windows-release.ps1` package.
fn files() -> [String; 5] {
    let program = |name: &str| format!("{name}{}", std::env::consts::EXE_SUFFIX);
    [
        program("paseo-desktop"),
        program("paseo-rs"),
        program("paseo-plugin-host"),
        "LICENSE".to_owned(),
        "third-party-notices.md".to_owned(),
    ]
}

fn complete(folder: &Path) -> bool {
    files().iter().all(|name| folder.join(name).is_file())
}

/// The folder of `executable`, if it is an unpacked archive this account may change.
pub(super) fn detect(executable: &Path) -> Option<PathBuf> {
    let folder = executable.parent()?;
    if executable.file_name() != Some(OsStr::new(&files()[0])) || !complete(folder) {
        return None;
    }
    let probe = folder.join(".paseo-update-probe");
    fs::create_dir(&probe).ok()?;
    fs::remove_dir(&probe).ok()?;
    Some(folder.to_path_buf())
}

/// Downloads, checks and unpacks a release. Returns the folder with its files.
pub(super) fn prepare(
    folder: &Path,
    version: &str,
    download: &Download,
    progress: &dyn Fn(u8) -> bool,
) -> Result<PathBuf, String> {
    let updates = folder.join(UPDATES);
    let directory = updates.join(version);
    let archive = directory.join("release");
    // An earlier run may have got this far without installing it.
    if check_digest(&archive, download).is_err() {
        // Windows keeps the files that are still running.
        let _ = remove(&updates);
        fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        fetch(download, &archive, progress)?;
        if let Err(error) = check_digest(&archive, download) {
            let _ = remove(&directory);
            return Err(error);
        }
    }
    let next = directory.join("next");
    remove(&next)?;
    fs::create_dir(&next).map_err(|error| error.to_string())?;
    // Windows ships bsdtar, which also reads zip archives.
    run(
        "tar",
        &[
            "-xf".as_ref(),
            archive.as_os_str(),
            "-C".as_ref(),
            next.as_os_str(),
            "--strip-components=1".as_ref(),
        ],
    )?;
    if !complete(&next) {
        return Err("the release archive is incomplete".to_owned());
    }
    Ok(next)
}

/// Moves the files in `next` to `folder`, or leaves `folder` as it was.
pub(super) fn install(folder: &Path, next: &Path) -> Result<(), String> {
    let previous = next.with_file_name("previous");
    remove(&previous)?;
    fs::create_dir(&previous).map_err(|error| error.to_string())?;
    let mut replaced = Vec::new();
    let result = fs::read_dir(next).and_then(|entries| {
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let target = folder.join(&name);
            let existed = target.exists();
            if existed {
                keep(&target, &previous.join(&name))?;
            }
            replaced.push((name, existed));
            fs::rename(entry.path(), target)?;
        }
        Ok(())
    });
    let Err(error) = result else {
        if let Some(directory) = next.parent() {
            let _ = remove(directory);
        }
        return Ok(());
    };
    for (name, existed) in replaced {
        let target = folder.join(&name);
        let restored = if existed {
            fs::rename(previous.join(&name), &target)
        } else {
            fs::remove_file(&target).or_else(|error| match error.kind() {
                std::io::ErrorKind::NotFound => Ok(()),
                _ => Err(error),
            })
        };
        if let Err(restore) = restored {
            return Err(format!(
                "{error}; the previous files are in {} ({restore})",
                previous.display()
            ));
        }
    }
    Err(error.to_string())
}

/// Keeps `file` at `to`. A running program can be renamed on Windows but not replaced; elsewhere
/// it stays in place until the new one takes its name in one step.
fn keep(file: &Path, to: &Path) -> std::io::Result<()> {
    if cfg!(windows) {
        fs::rename(file, to)
    } else {
        fs::hard_link(file, to).or_else(|_| fs::copy(file, to).map(drop))
    }
}

/// Starts the replaced app once this process has exited. Linux names a replaced executable
/// `… (deleted)`, so Rune cannot start it again itself.
#[cfg(any(target_os = "linux", all(test, unix)))]
pub(super) fn start_after(
    pid: u32,
    folder: &Path,
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};
    const SCRIPT: &str = "n=0; while [ $n -lt 300 ] && kill -0 \"$1\" 2>/dev/null; \
                          do sleep 0.1; n=$((n+1)); done; shift; exec \"$@\"";
    Command::new("/bin/sh")
        .args(["-c", SCRIPT, "sh", &pid.to_string()])
        .arg(folder.join(&files()[0]))
        .args(args)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
}

#[cfg(all(test, unix))]
mod tests {
    use std::process::Command;

    use super::*;

    fn write(folder: &Path, content: &str) {
        fs::create_dir_all(folder).unwrap();
        for name in files() {
            fs::write(folder.join(name), content).unwrap();
        }
    }

    fn digest(path: &Path) -> String {
        use sha2::Digest as _;
        sha2::Sha256::digest(fs::read(path).unwrap())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[test]
    fn only_an_unpacked_archive_is_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().join("Paseo.rs");
        write(&folder, "old");
        let executable = folder.join(&files()[0]);
        assert_eq!(detect(&executable), Some(folder.clone()));
        assert_eq!(detect(&folder.join(&files()[1])), None);
        // Only the programs were copied to a shared folder such as `~/.local/bin`.
        fs::remove_file(folder.join("LICENSE")).unwrap();
        assert_eq!(detect(&executable), None);
    }

    #[test]
    fn a_downloaded_archive_replaces_its_files_only() {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().join("app");
        write(&folder, "old");
        fs::write(folder.join("notes.txt"), "mine").unwrap();
        write(&directory.path().join("Paseo.rs-0.2.0-linux-x86_64"), "new");
        let update = folder.join(UPDATES).join("0.2.0");
        fs::create_dir_all(&update).unwrap();
        let archive = update.join("release");
        let packed = Command::new("tar")
            .arg("-C")
            .arg(directory.path())
            .arg("-czf")
            .arg(&archive)
            .arg("Paseo.rs-0.2.0-linux-x86_64")
            .status()
            .unwrap();
        assert!(packed.success());
        let download = Download {
            url: String::new(),
            size: 1,
            sha256: digest(&archive),
        };
        // The archive of an earlier run is used again.
        let next = prepare(&folder, "0.2.0", &download, &|_| false).unwrap();
        install(&folder, &next).unwrap();
        for name in files() {
            assert_eq!(fs::read_to_string(folder.join(name)).unwrap(), "new");
        }
        assert_eq!(
            fs::read_to_string(folder.join("notes.txt")).unwrap(),
            "mine"
        );
        assert!(!update.exists());
    }

    #[test]
    fn a_failed_installation_restores_every_file() {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().join("app");
        let next = folder.join("update/next");
        write(&folder, "old");
        write(&next, "new");
        // A folder in the way of a file cannot be replaced.
        fs::write(next.join("extra"), "new").unwrap();
        fs::create_dir_all(folder.join("extra/child")).unwrap();
        assert!(install(&folder, &next).is_err());
        for name in files() {
            assert_eq!(fs::read_to_string(folder.join(name)).unwrap(), "old");
        }
        assert!(folder.join("extra/child").is_dir());
    }

    #[test]
    fn the_new_app_starts_when_the_old_one_has_exited() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join(&files()[0]);
        fs::write(&program, "#!/bin/sh\nprintf %s \"$1\" > \"$0.args\"\n").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let mut old = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        start_after(old.id(), directory.path(), ["a b".into()]).unwrap();
        let started = directory.path().join(format!("{}.args", files()[0]));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!started.exists());
        old.kill().unwrap();
        old.wait().unwrap();
        for _ in 0..100 {
            if fs::read_to_string(&started).is_ok_and(|args| args == "a b") {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("the new app did not start");
    }
}
