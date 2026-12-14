//! Shared isolation checks for the CLI, bridge and live desktop interop suites.
use std::path::{Path, PathBuf};

use serde_json::Value;

#[path = "fake_claude.rs"]
mod fake_claude;

pub fn fake_claude_path() -> Option<PathBuf> {
    fake_claude::find().ok()
}

pub fn upstream() -> Option<(PathBuf, String, Value)> {
    const VAR: &str = "PASEO_RS_UPSTREAM_PASEO_HOME";
    let Some(home) = std::env::var_os(VAR) else {
        eprintln!("skipping upstream interop: {VAR} is not set");
        return None;
    };
    let default = std::env::home_dir().expect("user home").join(".paseo");
    let home = disposable_home(Path::new(&home), &default)
        .unwrap_or_else(|| panic!("{VAR} must name a disposable daemon home"));
    let (_, listen) = paseo_client::running_daemon_listen(&home).expect("running upstream daemon");
    let address: std::net::SocketAddr = listen.parse().expect("loopback socket address");
    assert!(address.ip().is_loopback() && !matches!(address.port(), 0 | 6767));
    let config: Value =
        serde_json::from_slice(&std::fs::read(home.join("config.json")).expect("upstream config"))
            .expect("config JSON");
    let provider = &config["agents"]["providers"]["claude"];
    let command = provider["command"][0]
        .as_str()
        .expect("explicit fake Claude command");
    assert_eq!(
        Path::new(command).file_stem().and_then(|s| s.to_str()),
        Some("paseo-agent-fake-claude"),
        "refusing to run upstream tests without fake Claude"
    );
    Some((home, listen, provider["env"].clone()))
}

fn disposable_home(path: &Path, default: &Path) -> Option<PathBuf> {
    if path.starts_with(default) {
        return None;
    }
    let home = path.canonicalize().ok()?;
    if !home.is_dir() || home.ends_with(".paseo") {
        return None;
    }
    // Only an absent default is safe to skip. Fail closed on other lookup errors.
    match default.canonicalize() {
        Ok(real) if home.starts_with(&real) => None,
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => None,
        _ => Some(home),
    }
}

#[cfg(unix)]
#[test]
fn disposable_home_rejects_symlinked_default_and_descendants() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let default = root.path().join(".paseo");
    let real = root.path().join("state");
    let child = real.join("child");
    let alias = root.path().join("alias");
    let other = root.path().join("state-test");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::create_dir(&other).unwrap();
    let expected = Some(other.canonicalize().unwrap());
    assert_eq!(disposable_home(&other, &default), expected);

    symlink(&real, &default).unwrap();
    symlink(&default, &alias).unwrap();
    for path in [&default, &real, &alias, &child, &alias.join("child")] {
        assert_eq!(disposable_home(path, &default), None, "{path:?}");
    }
    assert_eq!(disposable_home(&other, &default), expected);
}
