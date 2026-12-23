//! Replacing the running app with a published release.
//!
//! On macOS the disk image is downloaded into the user's cache, and the app in it is only
//! accepted when it carries the Developer ID signature of the same team as the running app.
//! Linux and Windows replace the files of the unpacked archive (`folder`). Builds that are
//! neither open the release page instead.

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use paseo_core::bounded_command::configure_background_command;
use sha2::Digest as _;

use super::{Download, folder};

const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

/// What this process runs from, if it may be replaced with a release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Installation {
    /// A signed macOS app.
    App(SignedApp),
    /// An unpacked Linux or Windows archive.
    Folder(PathBuf),
}

/// The signed app bundle this process runs from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SignedApp {
    bundle: PathBuf,
    identifier: String,
    team: String,
}

/// A verified copy of the new app, waiting to replace the running one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Staged {
    installation: Installation,
    /// The app bundle, or the folder with the unpacked files.
    files: PathBuf,
    version: String,
}

impl Installation {
    /// An installation that exists only in screenshots and tests.
    pub(crate) fn example() -> Self {
        Self::App(SignedApp {
            bundle: "/nonexistent/Paseo.rs.app".into(),
            identifier: "dev.paseo-rs.desktop".into(),
            team: "ABCDE12345".into(),
        })
    }

    /// The installation, if this process may replace it with a verified release.
    pub(crate) fn detect() -> Option<Self> {
        let executable = std::env::current_exe().ok()?;
        if cfg!(target_os = "macos") {
            SignedApp::detect(&executable).map(Self::App)
        } else {
            folder::detect(&executable).map(Self::Folder)
        }
    }

    /// Starts the installed release and quits this app.
    pub(crate) fn relaunch(&self, tx: &mut rune::Tx) {
        #[cfg(target_os = "linux")]
        if let Self::Folder(folder) = self
            && folder::start_after(std::process::id(), folder, std::env::args_os().skip(1)).is_ok()
        {
            tx.quit();
            return;
        }
        tx.relaunch();
    }
}

impl SignedApp {
    fn detect(executable: &Path) -> Option<Self> {
        let executable = fs::canonicalize(executable).ok()?;
        let bundle = executable.ancestors().nth(3).filter(|bundle| {
            bundle
                .extension()
                .is_some_and(|extension| extension == "app")
        })?;
        let output = Command::new("/usr/bin/codesign")
            .args(["--display", "--verbose=2"])
            .arg(bundle)
            .stdin(Stdio::null())
            .output()
            .ok()?;
        let (identifier, team) = signature(&String::from_utf8_lossy(&output.stderr))?;
        // Opened from its disk image, or by an account that may not change it.
        let probe = sibling(bundle, "probe").ok()?;
        fs::create_dir(&probe).ok()?;
        fs::remove_dir(&probe).ok()?;
        Some(Self {
            bundle: bundle.to_path_buf(),
            identifier,
            team,
        })
    }

    fn verify(&self, app: &Path, version: &str) -> Result<(), String> {
        let requirement = format!(
            "-R=identifier \"{}\" and anchor apple generic and certificate leaf[subject.OU] = \"{}\"",
            self.identifier, self.team
        );
        run(
            "/usr/bin/codesign",
            &[
                "--verify".as_ref(),
                "--deep".as_ref(),
                "--strict".as_ref(),
                requirement.as_ref(),
                app.as_os_str(),
            ],
        )?;
        let found = run(
            "/usr/bin/plutil",
            &[
                "-extract".as_ref(),
                "CFBundleShortVersionString".as_ref(),
                "raw".as_ref(),
                "-o".as_ref(),
                "-".as_ref(),
                app.join("Contents/Info.plist").as_os_str(),
            ],
        )?;
        let expected = version.split(['-', '+']).next().unwrap_or(version);
        if found.trim() != expected {
            return Err(format!(
                "expected version {expected}, but the app is {}",
                found.trim()
            ));
        }
        Ok(())
    }
}

/// Reads the identifier and team from `codesign --display`. An ad-hoc signature has no team.
fn signature(description: &str) -> Option<(String, String)> {
    let field = |name: &str| {
        description
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
    };
    let team = field("TeamIdentifier")
        .filter(|team| team.len() == 10 && team.bytes().all(|byte| byte.is_ascii_alphanumeric()))?;
    let identifier = field("Identifier").filter(|identifier| {
        identifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
    })?;
    Some((identifier.to_owned(), team.to_owned()))
}

/// Downloads and verifies a release. `progress` receives the percentage and returns whether
/// to go on.
pub(crate) fn prepare(
    installation: &Installation,
    version: &str,
    download: &Download,
    progress: &dyn Fn(u8) -> bool,
) -> Result<Staged, String> {
    let files = match installation {
        Installation::App(app) => prepare_app(app, version, download, progress)?,
        Installation::Folder(folder) => folder::prepare(folder, version, download, progress)?,
    };
    Ok(Staged {
        installation: installation.clone(),
        files,
        version: version.to_owned(),
    })
}

fn prepare_app(
    installation: &SignedApp,
    version: &str,
    download: &Download,
    progress: &dyn Fn(u8) -> bool,
) -> Result<PathBuf, String> {
    let updates = std::env::home_dir()
        .ok_or("no home directory")?
        .join("Library/Caches")
        .join(&installation.identifier)
        .join("updates");
    let directory = updates.join(version);
    let app = directory.join("Paseo.rs.app");
    // An earlier run may have got this far without installing it.
    if app.is_dir() && installation.verify(&app, version).is_ok() {
        return Ok(app);
    }
    remove(&updates)?;
    fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let image = directory.join("Paseo.rs.dmg");
    fetch(download, &image, progress)?;
    let result = check_digest(&image, download)
        .and_then(|()| copy_from_image(&image, &directory.join("mount"), &app))
        .and_then(|()| installation.verify(&app, version));
    let _ = fs::remove_file(&image);
    if let Err(error) = result {
        let _ = fs::remove_dir_all(&directory);
        return Err(error);
    }
    Ok(app)
}

/// macOS programs come from the system, whatever `PATH` says.
fn curl() -> &'static str {
    if cfg!(target_os = "macos") {
        "/usr/bin/curl"
    } else {
        "curl"
    }
}

pub(super) fn fetch(
    download: &Download,
    to: &Path,
    progress: &dyn Fn(u8) -> bool,
) -> Result<(), String> {
    let mut child = configure_background_command(&mut Command::new(curl()))
        .args(["--fail", "--silent", "--show-error", "--location"])
        .args(["--proto", "=https", "--proto-redir", "=https"])
        // Give up on a connection that stays silent, not on a slow one.
        .args([
            "--connect-timeout",
            "15",
            "--speed-limit",
            "1",
            "--speed-time",
            "60",
        ])
        .args(["--max-filesize", &download.size.to_string()])
        .arg("--output")
        .arg(to)
        .arg(&download.url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not start the download: {error}"))?;
    loop {
        match child.try_wait() {
            Ok(None) => {}
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => {
                let mut message = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = stderr.read_to_string(&mut message);
                }
                return Err(message.trim().to_owned());
            }
            Err(error) => return Err(error.to_string()),
        }
        let received = fs::metadata(to).map_or(0, |metadata| metadata.len());
        let percent = received.saturating_mul(100) / download.size.max(1);
        if !progress(percent.min(100) as u8) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("the download was cancelled".to_owned());
        }
        std::thread::sleep(PROGRESS_INTERVAL);
    }
}

pub(super) fn check_digest(path: &Path, download: &Download) -> Result<(), String> {
    let mut file = fs::File::open(path).map_err(|error| error.to_string())?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if digest.eq_ignore_ascii_case(&download.sha256) {
        Ok(())
    } else {
        Err("the downloaded file does not match the release".to_owned())
    }
}

fn copy_from_image(image: &Path, mount: &Path, app: &Path) -> Result<(), String> {
    fs::create_dir_all(mount).map_err(|error| error.to_string())?;
    run(
        "/usr/bin/hdiutil",
        &[
            "attach".as_ref(),
            "-nobrowse".as_ref(),
            "-readonly".as_ref(),
            "-noautoopen".as_ref(),
            "-mountpoint".as_ref(),
            mount.as_os_str(),
            image.as_os_str(),
        ],
    )?;
    let copied = copy(&mount.join("Paseo.rs.app"), app);
    let detached = run(
        "/usr/bin/hdiutil",
        &["detach".as_ref(), "-force".as_ref(), mount.as_os_str()],
    );
    copied.and(detached.map(drop))
}

fn copy(from: &Path, to: &Path) -> Result<(), String> {
    run("/usr/bin/ditto", &[from.as_os_str(), to.as_os_str()]).map(drop)
}

impl Staged {
    /// A copy that exists only in screenshots and tests.
    pub(crate) fn example(version: &str) -> Self {
        Self {
            installation: Installation::example(),
            files: "/nonexistent/staged/Paseo.rs.app".into(),
            version: version.to_owned(),
        }
    }

    pub(crate) fn version(&self) -> &str {
        &self.version
    }

    /// Puts the new app where the running one is. The running process keeps its open files.
    pub(crate) fn install(&self) -> Result<(), String> {
        let installation = match &self.installation {
            Installation::App(app) => app,
            Installation::Folder(folder) => return folder::install(folder, &self.files),
        };
        let bundle = &installation.bundle;
        // Only a rename on the same volume replaces the app in one step. Verify what is
        // renamed: the cache could have changed since the download.
        let next = sibling(bundle, "next")?;
        remove(&next)?;
        let ready = copy(&self.files, &next)
            .and_then(|()| installation.verify(&next, &self.version))
            .and_then(|()| replace(bundle, &next));
        if ready.is_err() {
            let _ = remove(&next);
        } else if let Some(directory) = self.files.parent() {
            let _ = remove(directory);
        }
        ready
    }
}

/// Moves `next` to `bundle`, or leaves `bundle` as it was.
fn replace(bundle: &Path, next: &Path) -> Result<(), String> {
    let previous = sibling(bundle, "previous")?;
    remove(&previous)?;
    fs::rename(bundle, &previous).map_err(|error| error.to_string())?;
    if let Err(error) = fs::rename(next, bundle) {
        return match fs::rename(&previous, bundle) {
            Ok(()) => Err(error.to_string()),
            Err(restore) => Err(format!(
                "{error}; the previous app is at {} ({restore})",
                previous.display()
            )),
        };
    }
    let _ = remove(&previous);
    Ok(())
}

/// A hidden path beside the app, on the same volume.
fn sibling(bundle: &Path, purpose: &str) -> Result<PathBuf, String> {
    let name = bundle
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or("the app has no usable name")?;
    Ok(bundle.with_file_name(format!(".{name}.{purpose}")))
}

pub(super) fn remove(path: &Path) -> Result<(), String> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("could not remove {}: {error}", path.display()))
        }
        _ => Ok(()),
    }
}

pub(super) fn run(program: &str, args: &[&std::ffi::OsStr]) -> Result<String, String> {
    let output = configure_background_command(&mut Command::new(program))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("could not run {program}: {error}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let message = String::from_utf8_lossy(&output.stderr);
    Err(format!("{program}: {}", message.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_developer_id_signature_names_a_team() {
        assert_eq!(
            signature(
                "Executable=/A.app\nIdentifier=dev.paseo-rs.desktop\nTeamIdentifier=ABCDE12345\n"
            ),
            Some(("dev.paseo-rs.desktop".into(), "ABCDE12345".into()))
        );
        for unsigned in [
            "Identifier=dev.paseo-rs.desktop\nSignature=adhoc\nTeamIdentifier=not set\n",
            "/A.app: code object is not signed at all\n",
            "Identifier=a\" or true\nTeamIdentifier=ABCDE12345\n",
        ] {
            assert_eq!(signature(unsigned), None, "{unsigned}");
        }
    }

    #[test]
    fn a_test_binary_is_not_an_installation() {
        assert_eq!(Installation::detect(), None);
    }

    #[test]
    fn replaces_the_app_or_leaves_it_alone() {
        let directory = tempfile::tempdir().unwrap();
        let bundle = directory.path().join("Paseo.rs.app");
        let next = sibling(&bundle, "next").unwrap();
        fs::create_dir(&bundle).unwrap();
        fs::write(bundle.join("version"), "old").unwrap();
        assert!(replace(&bundle, &next).is_err());
        assert_eq!(fs::read_to_string(bundle.join("version")).unwrap(), "old");

        fs::create_dir(&next).unwrap();
        fs::write(next.join("version"), "new").unwrap();
        // Left behind by an update that was cut short.
        fs::create_dir(sibling(&bundle, "previous").unwrap()).unwrap();
        replace(&bundle, &next).unwrap();
        assert_eq!(fs::read_to_string(bundle.join("version")).unwrap(), "new");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn refuses_a_file_other_than_the_released_one() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        fs::write(&path, "abc").unwrap();
        let mut download = Download {
            url: String::new(),
            size: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
        };
        assert_eq!(check_digest(&path, &download), Ok(()));
        download.sha256.replace_range(..1, "c");
        assert!(check_digest(&path, &download).is_err());
    }
}
