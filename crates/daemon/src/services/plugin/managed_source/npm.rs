use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{ProcessFailure, run_process};

const NPM_TIMEOUT: Duration = Duration::from_secs(120);
const NPM_REQUIRED_MESSAGE: &str = "npm is required on the daemon host to acquire or check npm plugins. Install Node.js with npm and make npm available on the daemon's PATH.";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NpmArtifact {
    pub version: String,
    pub resolved: String,
    pub integrity: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AcquiredNpm {
    pub package_name: String,
    pub artifact: NpmArtifact,
}

fn npm_source_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(
            r"^(?P<name>(?:@[a-z0-9][a-z0-9._-]*/)?[a-z0-9][a-z0-9._-]*)(?:@(?P<spec>[^:@/\\]+))?$",
        )
        .expect("npm source pattern is valid")
    })
}

fn npm_package_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"^(?:@[a-z0-9][\w.-]*/)?[a-z0-9][\w.-]*$")
            .expect("npm package pattern is valid")
    })
}

pub(crate) fn is_npm_source(source: &str) -> bool {
    source.starts_with("npm:") || npm_source_pattern().is_match(source)
}

pub(crate) fn is_npm_package_name(name: &str) -> bool {
    npm_package_pattern().is_match(name)
}

fn parse_npm_source(source: &str) -> Result<(String, String), String> {
    let spec = source.strip_prefix("npm:").unwrap_or(source);
    let captures = npm_source_pattern().captures(spec).ok_or_else(|| {
        format!(
            "Invalid npm plugin source: {source}. Use npm:package or npm:@scope/package@version, tag, or range."
        )
    })?;
    let package_name = captures
        .name("name")
        .expect("npm source pattern captures the package name")
        .as_str()
        .to_owned();
    let requested_spec = captures.name("spec").map_or("latest", |spec| spec.as_str());
    if requested_spec.trim().is_empty() || requested_spec != requested_spec.trim() {
        return Err(
            "An npm version, tag, or range must be non-empty without surrounding spaces".to_owned(),
        );
    }
    Ok((package_name, requested_spec.to_owned()))
}

pub(crate) async fn acquire_npm(
    source: &str,
    install_root: &Path,
    target: Option<&NpmArtifact>,
    npm_override: Option<&Path>,
) -> Result<AcquiredNpm, String> {
    let (package_name, requested_spec) = parse_npm_source(source)?;
    let mut dependencies = Map::new();
    dependencies.insert(package_name.clone(), Value::String(requested_spec));
    let document = json!({
        "name": "paseo-plugin-installation",
        "version": "1.0.0",
        "private": true,
        "dependencies": Value::Object(dependencies),
    });
    std::fs::write(
        install_root.join("package.json"),
        serde_json::to_string(&document).map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("failed to write npm package.json: {error}"))?;

    let npm = require_npm(npm_override)?;
    let args = [
        "install",
        "--ignore-scripts",
        "--legacy-peer-deps",
        "--no-audit",
        "--no-fund",
        "--package-lock=true",
        "--lockfile-version=3",
        "--omit-lockfile-registry-resolved=false",
        "--include=prod",
        "--omit=dev",
        "--global=false",
        "--workspaces=false",
    ]
    .map(str::to_owned);
    let output = run_process(&npm, &args, Some(install_root), &[], NPM_TIMEOUT)
        .await
        .map_err(|failure| match failure {
            ProcessFailure::Spawn(error) => {
                format!("npm install failed to start for {package_name}: {error}")
            }
            ProcessFailure::TimedOut => format!("npm install timed out for {package_name}"),
        })?;
    if output.exit_code != Some(0) {
        return Err(format!(
            "npm install failed for {package_name} (exit code: {})\n{}",
            output.exit_code.unwrap_or(-1),
            output.stderr.trim()
        ));
    }
    let installed = read_npm_artifact(install_root, &package_name)?;
    if target.is_some_and(|target| !is_same_npm_artifact(&installed, target)) {
        return Err(format!(
            "npm artifact changed since review for {package_name}"
        ));
    }
    Ok(AcquiredNpm {
        package_name,
        artifact: installed,
    })
}

/// Mirrors serve the reviewed tarball from their own URL, so the content hash identifies it.
pub(crate) fn is_same_npm_artifact(installed: &NpmArtifact, target: &NpmArtifact) -> bool {
    installed.version == target.version && installed.integrity == target.integrity
}

pub(crate) fn read_npm_artifact(
    install_root: &Path,
    package_name: &str,
) -> Result<NpmArtifact, String> {
    let lock_source = std::fs::read_to_string(install_root.join("package-lock.json"))
        .map_err(|error| format!("unreadable npm package-lock.json: {error}"))?;
    let lock: Value = serde_json::from_str(&lock_source)
        .map_err(|error| format!("invalid npm package-lock.json: {error}"))?;
    let lock_version = lock
        .get("lockfileVersion")
        .and_then(Value::as_u64)
        .ok_or_else(|| "invalid npm package-lock.json: missing lockfileVersion".to_owned())?;
    if lock_version < 2 {
        return Err("invalid npm package-lock.json: lockfileVersion must be at least 2".to_owned());
    }
    let entry = lock
        .get("packages")
        .and_then(Value::as_object)
        .and_then(|packages| packages.get(&format!("node_modules/{package_name}")));
    let field = |name: &str| -> Option<String> {
        entry
            .and_then(|entry| entry.get(name))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let (Some(version), Some(resolved), Some(integrity)) =
        (field("version"), field("resolved"), field("integrity"))
    else {
        return Err(format!("Missing npm artifact for {package_name}"));
    };

    let installed_source = std::fs::read_to_string(
        install_root
            .join("node_modules")
            .join(package_name)
            .join("package.json"),
    )
    .map_err(|error| format!("unreadable installed npm package.json: {error}"))?;
    let installed: Value = serde_json::from_str(&installed_source)
        .map_err(|error| format!("invalid installed npm package.json: {error}"))?;
    let installed_name = installed
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Invalid npm package: {package_name}"))?;
    let installed_version = installed
        .get("version")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Invalid npm package: {package_name}"))?;

    let root_source = std::fs::read_to_string(install_root.join("package.json"))
        .map_err(|error| format!("unreadable npm package.json: {error}"))?;
    let root: Value = serde_json::from_str(&root_source)
        .map_err(|error| format!("invalid npm package.json: {error}"))?;
    let dependencies = root
        .get("dependencies")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("Invalid npm package: {package_name}"))?;
    let dependencies_valid = dependencies.values().all(|value| value.as_str().is_some());
    if !dependencies_valid
        || dependencies.len() != 1
        || !dependencies.contains_key(package_name)
        || installed_name != package_name
        || installed_version != version
    {
        return Err(format!(
            "Installed npm package does not match its acquisition artifacts: {package_name}"
        ));
    }
    Ok(NpmArtifact {
        version,
        resolved,
        integrity,
    })
}

pub(crate) async fn resolve_npm(
    package_name: &str,
    selector: &str,
    cwd: &Path,
    npm_override: Option<&Path>,
) -> Result<NpmArtifact, String> {
    parse_npm_source(&format!("npm:{package_name}@{selector}"))?;
    let npm = require_npm(npm_override)?;
    let args = vec![
        "view".to_owned(),
        format!("{package_name}@{selector}"),
        "version".to_owned(),
        "dist".to_owned(),
        "--json".to_owned(),
    ];
    let output = run_process(&npm, &args, Some(cwd), &[], NPM_TIMEOUT)
        .await
        .map_err(|failure| match failure {
            ProcessFailure::Spawn(error) => format!("npm view failed to start: {error}"),
            ProcessFailure::TimedOut => "npm view timed out".to_owned(),
        })?;
    if output.exit_code != Some(0) {
        return Err(format!(
            "npm view failed for {package_name}@{selector} (exit code: {})\n{}",
            output.exit_code.unwrap_or(-1),
            output.stderr.trim()
        ));
    }
    let raw: Value = serde_json::from_str(output.stdout.trim())
        .map_err(|error| format!("invalid npm view output: {error}"))?;
    let entries: Vec<Value> = match raw {
        Value::Array(entries) => entries,
        other => vec![other],
    };
    let mut latest: Option<NpmArtifact> = None;
    for entry in entries {
        let artifact = parse_view_entry(&entry)?;
        match &latest {
            Some(current)
                if compare_npm_versions(&artifact.version, &current.version)?
                    != Ordering::Greater => {}
            _ => latest = Some(artifact),
        }
    }
    latest.ok_or_else(|| format!("No npm version matches {package_name}@{selector}"))
}

fn parse_view_entry(entry: &Value) -> Result<NpmArtifact, String> {
    let version = entry
        .get("version")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "invalid npm view output: missing version".to_owned())?;
    let dist = entry
        .get("dist")
        .and_then(Value::as_object)
        .ok_or_else(|| "invalid npm view output: missing dist".to_owned())?;
    let tarball = dist
        .get("tarball")
        .and_then(Value::as_str)
        .filter(|value| is_url(value))
        .ok_or_else(|| "invalid npm view output: invalid tarball URL".to_owned())?;
    let integrity = dist
        .get("integrity")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "invalid npm view output: missing integrity".to_owned())?;
    Ok(NpmArtifact {
        version: version.to_owned(),
        resolved: tarball.to_owned(),
        integrity: integrity.to_owned(),
    })
}

pub(crate) fn is_url(value: &str) -> bool {
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    !scheme.is_empty()
        && scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
        && !rest.is_empty()
        && !value.chars().any(char::is_whitespace)
}

pub(crate) fn compare_npm_versions(left: &str, right: &str) -> Result<Ordering, String> {
    let left = NpmVersion::parse(left)?;
    let right = NpmVersion::parse(right)?;
    Ok(left.compare(&right))
}

#[derive(Debug)]
struct NpmVersion {
    core: (u64, u64, u64),
    prerelease: Vec<String>,
}

impl NpmVersion {
    fn parse(input: &str) -> Result<Self, String> {
        let without_build = input.split('+').next().unwrap_or(input);
        let (core, prerelease) = without_build
            .split_once('-')
            .map_or((without_build, ""), |(core, prerelease)| (core, prerelease));
        let mut components = core.split('.');
        let mut next = |name: &str| -> Result<u64, String> {
            let component = components
                .next()
                .ok_or_else(|| format!("invalid semver version {input:?}: missing {name}"))?;
            if component.is_empty() || !component.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(format!(
                    "invalid semver version {input:?}: invalid {name} component"
                ));
            }
            component
                .parse::<u64>()
                .map_err(|_| format!("invalid semver version {input:?}: invalid {name} component"))
        };
        let major = next("major")?;
        let minor = next("minor")?;
        let patch = next("patch")?;
        if components.next().is_some() {
            return Err(format!("invalid semver version {input:?}"));
        }
        let prerelease = if prerelease.is_empty() {
            Vec::new()
        } else {
            let parts: Vec<String> = prerelease.split('.').map(str::to_owned).collect();
            if parts.iter().any(String::is_empty) {
                return Err(format!("invalid semver version {input:?}"));
            }
            parts
        };
        Ok(Self {
            core: (major, minor, patch),
            prerelease,
        })
    }

    fn compare(&self, other: &Self) -> Ordering {
        self.core.cmp(&other.core).then_with(|| {
            match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (left, right) in self.prerelease.iter().zip(&other.prerelease) {
                        let ordering = compare_prerelease_identifier(left, right);
                        if ordering != Ordering::Equal {
                            return ordering;
                        }
                    }
                    self.prerelease.len().cmp(&other.prerelease.len())
                }
            }
        })
    }
}

fn compare_prerelease_identifier(left: &str, right: &str) -> Ordering {
    let left_numeric = left.bytes().all(|byte| byte.is_ascii_digit());
    let right_numeric = right.bytes().all(|byte| byte.is_ascii_digit());
    match (left_numeric, right_numeric) {
        (true, true) => {
            let left = left.parse::<u64>().unwrap_or(u64::MAX);
            let right = right.parse::<u64>().unwrap_or(u64::MAX);
            left.cmp(&right)
        }
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => left.cmp(right),
    }
}

pub(crate) fn require_npm(npm_override: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = npm_override {
        if is_executable_file(path) {
            return Ok(path.to_path_buf());
        }
        return Err(NPM_REQUIRED_MESSAGE.to_owned());
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return Err(NPM_REQUIRED_MESSAGE.to_owned());
    };
    for directory in std::env::split_paths(&path_var) {
        for name in npm_executable_names() {
            let candidate = directory.join(name);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }
    Err(NPM_REQUIRED_MESSAGE.to_owned())
}

fn npm_executable_names() -> &'static [&'static str] {
    npm_executable_names_for(cfg!(windows))
}

fn npm_executable_names_for(windows: bool) -> &'static [&'static str] {
    if windows {
        &["npm.cmd", "npm.exe", "npm"]
    } else {
        &["npm"]
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_npm_candidates_include_cmd_and_unix_stays_unchanged() {
        let windows = npm_executable_names_for(true);
        assert_eq!(windows.first(), Some(&"npm.cmd"));
        assert!(windows.contains(&"npm.exe"));
        assert!(windows.contains(&"npm"));
        assert_eq!(npm_executable_names_for(false), &["npm"]);
        #[cfg(windows)]
        assert_eq!(npm_executable_names(), npm_executable_names_for(true));
        #[cfg(not(windows))]
        assert_eq!(npm_executable_names(), &["npm"]);
    }
}
