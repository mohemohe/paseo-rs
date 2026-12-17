use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use paseo_protocol::{
    PluginListing, PluginListingCategory, PluginListingDetail, PluginListingIndex,
    PluginRegistryIdentity, PluginRegistryInfo, PluginSourceIdentity,
};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use super::npm::{is_npm_package_name, is_url};
use super::{
    InstallInput, PluginUpdateTarget, ProcessFailure, redact_remote_credentials,
    run_process_with_stdin,
};

pub(crate) const DEFAULT_PLUGIN_REGISTRY_URL: &str = "https://plugins.paseo.sh";

const REGISTRY_TIMEOUT: Duration = Duration::from_secs(35);
const STATUS_MARKER: &str = "\n__PASEO_STATUS__";

#[derive(Clone, Debug, Default)]
pub(crate) struct RegistryOptions {
    pub default_url: Option<String>,
    /// Registry host (`host` or `host:port`) to `Authorization` header.
    pub registries: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedRegistryPlugin {
    pub input: InstallInput,
    pub target: PluginUpdateTarget,
    pub artifact: RegistryArtifact,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RegistryArtifact {
    Npm {
        package: String,
    },
    Git {
        remote: String,
        plugin_path: Option<String>,
    },
}

fn registry_id_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"^[a-z0-9]+(?:-[a-z0-9]+)*/[a-z0-9]+(?:-[a-z0-9]+)*$")
            .expect("registry id pattern is valid")
    })
}

pub(crate) fn is_registry_id(id: &str) -> bool {
    registry_id_pattern().is_match(id)
}

/// `parsePluginRegistryReference` from the protocol package: a bare `owner/plugin`
/// or `host[:port]/owner/plugin` names a registry listing.
pub(crate) fn parse_registry_reference(
    source: &str,
    default_url: Option<&str>,
) -> Option<PluginRegistryIdentity> {
    let segments: Vec<&str> = source.split('/').collect();
    if segments.len() == 2 && is_registry_id(source) {
        let default = default_url.unwrap_or(DEFAULT_PLUGIN_REGISTRY_URL);
        return Some(PluginRegistryIdentity {
            url: default.trim_end_matches('/').to_owned(),
            id: source.to_owned(),
        });
    }
    if segments.len() != 3 {
        return None;
    }
    let host = segments[0];
    if host.is_empty() || !host.contains(['.', ':']) || host.contains(['@', '?', '#', '\\']) {
        return None;
    }
    let id = format!("{}/{}", segments[1], segments[2]);
    if !is_registry_id(&id) {
        return None;
    }
    Some(PluginRegistryIdentity {
        url: format!("https://{host}"),
        id,
    })
}

#[derive(Debug)]
struct UrlParts {
    scheme: String,
    host: String,
    hostname: String,
    has_credentials: bool,
}

fn split_url(value: &str) -> Option<UrlParts> {
    let (scheme, rest) = value.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return None;
    }
    let (has_credentials, host_port) = match authority.rfind('@') {
        Some(index) => (true, &authority[index + 1..]),
        None => (false, authority),
    };
    if host_port.is_empty() {
        return None;
    }
    let (hostname, port) = if host_port.starts_with('[') {
        let end = host_port.find(']')?;
        let remainder = &host_port[end + 1..];
        let port = if remainder.is_empty() {
            ""
        } else {
            remainder.strip_prefix(':')?
        };
        (&host_port[..=end], port)
    } else {
        match host_port.rsplit_once(':') {
            Some((host, port)) => (host, port),
            None => (host_port, ""),
        }
    };
    if hostname.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let hostname = hostname.to_ascii_lowercase();
    let default_port = (scheme == "http" && port == "80") || (scheme == "https" && port == "443");
    let host = if port.is_empty() || default_port {
        hostname.clone()
    } else {
        format!("{hostname}:{port}")
    };
    Some(UrlParts {
        scheme,
        host,
        hostname,
        has_credentials,
    })
}

/// Request headers for a registry, with its configured credentials. Rejects unsafe bases.
fn registry_headers(
    url: &str,
    options: &RegistryOptions,
) -> Result<(Option<String>, String), String> {
    let Some(parts) = split_url(url) else {
        return Err("Registry base must be an HTTP(S) URL without credentials".to_owned());
    };
    if parts.has_credentials {
        return Err("Registry base must be an HTTP(S) URL without credentials".to_owned());
    }
    let authorization = options.registries.get(&parts.host).cloned();
    if authorization.is_some()
        && parts.scheme != "https"
        && !matches!(parts.hostname.as_str(), "localhost" | "127.0.0.1" | "[::1]")
    {
        return Err("Registry credentials require HTTPS".to_owned());
    }
    Ok((authorization, parts.host))
}

pub(super) fn resolve_default_registry_url(
    configured: Option<&str>,
    environment: Option<&str>,
) -> String {
    configured
        .filter(|url| !url.is_empty())
        .or_else(|| environment.filter(|url| !url.is_empty()))
        .unwrap_or(DEFAULT_PLUGIN_REGISTRY_URL)
        .trim_end_matches('/')
        .to_owned()
}

pub(super) fn default_registry_url(options: &RegistryOptions) -> String {
    let environment = std::env::var("PASEO_PLUGIN_REGISTRY").ok();
    resolve_default_registry_url(options.default_url.as_deref(), environment.as_deref())
}

struct HttpResponse {
    status: u16,
    body: String,
}

/// curl arguments for a registry request. The Authorization header is read from stdin
/// (`--header @-`) so the credential never appears in process arguments. `-q` must be
/// the first argument so curl ignores the user's `~/.curlrc` (e.g. `--trace` logging
/// the stdin header to a file).
fn registry_curl_args(url: &str, has_authorization: bool, install_intent: bool) -> Vec<String> {
    let mut args = vec![
        "-q".to_owned(),
        "--silent".to_owned(),
        "--show-error".to_owned(),
        "--max-time".to_owned(),
        "30".to_owned(),
        "--max-redirs".to_owned(),
        "0".to_owned(),
        "--proto".to_owned(),
        "=http,https".to_owned(),
        "--noproxy".to_owned(),
        "*".to_owned(),
        "--header".to_owned(),
        "Accept: application/json".to_owned(),
    ];
    if has_authorization {
        args.push("--header".to_owned());
        args.push("@-".to_owned());
    }
    if install_intent {
        args.push("--header".to_owned());
        args.push("X-Paseo-Install: 1".to_owned());
    }
    args.push("--url".to_owned());
    args.push(url.to_owned());
    args.push("--write-out".to_owned());
    args.push(format!("{STATUS_MARKER}%{{http_code}}"));
    args
}

fn registry_curl_stdin(authorization: Option<&str>) -> Option<String> {
    authorization.map(|value| format!("Authorization: {value}\n"))
}

async fn fetch_registry(
    url: &str,
    authorization: Option<&str>,
    install_intent: bool,
) -> Result<HttpResponse, ()> {
    fetch_registry_with_curl(Path::new("curl"), url, authorization, install_intent).await
}

async fn fetch_registry_with_curl(
    program: &Path,
    url: &str,
    authorization: Option<&str>,
    install_intent: bool,
) -> Result<HttpResponse, ()> {
    if authorization.is_some_and(|value| value.contains(['\r', '\n'])) {
        return Err(());
    }
    let args = registry_curl_args(url, authorization.is_some(), install_intent);
    let stdin = registry_curl_stdin(authorization);
    let output = run_process_with_stdin(
        program,
        &args,
        None,
        &[],
        stdin.as_deref().map(str::as_bytes),
        REGISTRY_TIMEOUT,
    )
    .await
    .map_err(|_: ProcessFailure| ())?;
    if output.exit_code != Some(0) {
        return Err(());
    }
    let Some((body, status)) = output.stdout.rsplit_once(STATUS_MARKER) else {
        return Err(());
    };
    let status: u16 = status.trim().parse().map_err(|_| ())?;
    if (300..400).contains(&status) {
        return Err(());
    }
    Ok(HttpResponse {
        status,
        body: body.to_owned(),
    })
}

/// Reads a display document from the default registry; never used to choose what installs.
async fn read_registry_document(options: &RegistryOptions, path: &str) -> Result<Value, String> {
    let base = default_registry_url(options);
    let url = format!("{base}/{path}");
    // Built before the request, so a registry setup error reaches the user instead of "Retry later".
    let (authorization, _) = registry_headers(&base, options)?;
    let response = fetch_registry(&url, authorization.as_deref(), false)
        .await
        .map_err(|()| format!("Could not reach plugin registry {url}. Retry later."))?;
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "Plugin registry returned {} for {path}",
            response.status
        ));
    }
    serde_json::from_str(&response.body)
        .map_err(|error| format!("Plugin registry returned invalid JSON for {path}: {error}"))
}

/// The default registry's plugin directory, for browsing, without listings this host cannot read.
pub(crate) async fn list_registry_plugins(
    options: &RegistryOptions,
) -> Result<PluginListingIndex, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct IndexEnvelope {
        schema_version: i64,
        registry: PluginRegistryInfo,
        categories: Vec<PluginListingCategory>,
        plugins: Vec<Value>,
        featured: Vec<String>,
        generated_at: String,
    }
    let document = read_registry_document(options, "index.json").await?;
    let envelope: IndexEnvelope = serde_json::from_value(document)
        .map_err(|error| format!("Invalid plugin registry index: {error}"))?;
    let mut plugins = Vec::new();
    for listing in envelope.plugins {
        if !published_listing_valid(&listing) {
            continue;
        }
        if let Ok(parsed) = serde_json::from_value::<PluginListing>(listing) {
            plugins.push(parsed);
        }
    }
    Ok(PluginListingIndex {
        schema_version: envelope.schema_version,
        registry: envelope.registry,
        categories: envelope.categories,
        plugins,
        featured: envelope.featured,
        generated_at: envelope.generated_at,
    })
}

/// One listing with its overview, for the plugin's page.
pub(crate) async fn get_registry_plugin(
    id: &str,
    options: &RegistryOptions,
) -> Result<PluginListingDetail, String> {
    if !is_registry_id(id) {
        return Err(format!("Invalid plugin registry ID: {id}"));
    }
    let document = read_registry_document(options, &format!("plugins/{id}.json")).await?;
    if !published_listing_valid(&document) {
        return Err(format!("Invalid plugin registry listing: {id}"));
    }
    let detail: PluginListingDetail = serde_json::from_value(document)
        .map_err(|error| format!("Invalid plugin registry listing {id}: {error}"))?;
    if detail.listing.id != id {
        return Err("Registry returned a different plugin ID".to_owned());
    }
    Ok(detail)
}

pub(crate) async fn resolve_registry_plugin(
    identity: &PluginRegistryIdentity,
    options: &RegistryOptions,
    install: bool,
) -> Result<ResolvedRegistryPlugin, String> {
    if !is_registry_id(&identity.id) {
        return Err(format!("Invalid plugin registry ID: {}", identity.id));
    }
    let (authorization, host) = registry_headers(&identity.url, options)?;
    let url = format!(
        "{}/plugins/{}.json",
        identity.url.trim_end_matches('/'),
        identity.id
    );
    let response = fetch_registry(&url, authorization.as_deref(), install)
        .await
        .map_err(|()| {
            let guidance = if install {
                format!(
                    "Plugin {} was not installed. Retry or use an explicit npm: or github: source.",
                    identity.id
                )
            } else {
                format!("Could not check updates for {}. Retry later.", identity.id)
            };
            format!("Could not reach plugin registry {url}. {guidance}")
        })?;
    if response.status == 404 {
        let guidance = if install {
            format!(
                "If you intended a local directory, use ./{}. If you intended a GitHub source, use git:{}, or a full Git URL for another Git host.",
                identity.id, identity.id
            )
        } else {
            "Check that the installed plugin is still published in this registry before updating."
                .to_owned()
        };
        return Err(format!(
            "Plugin {} was not found in registry {host}. {guidance}",
            identity.id
        ));
    }
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "Registry {host} returned {} for {}",
            response.status, identity.id
        ));
    }
    let document: Value = serde_json::from_str(&response.body)
        .map_err(|error| format!("Registry {host} returned invalid JSON: {error}"))?;
    let Some(object) = document.as_object() else {
        return Err("Invalid registry plugin document".to_owned());
    };
    let document_id = object
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "Invalid registry plugin document: missing id".to_owned())?;
    if !is_registry_id(document_id) {
        return Err("Invalid registry plugin document: invalid id".to_owned());
    }
    if document_id != identity.id {
        return Err("Registry returned a different plugin ID".to_owned());
    }
    let artifact = object
        .get("artifact")
        .and_then(Value::as_object)
        .ok_or_else(|| "Invalid registry plugin document: missing artifact".to_owned())?;
    let kind = artifact
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "Invalid registry plugin artifact".to_owned())?;
    match kind {
        "npm" => {
            let package = artifact
                .get("package")
                .and_then(Value::as_str)
                .filter(|package| is_npm_package_name(package))
                .ok_or_else(|| "Invalid registry npm artifact: invalid package".to_owned())?;
            let version = artifact
                .get("version")
                .and_then(Value::as_str)
                .filter(|version| npm_version_pattern().is_match(version))
                .ok_or_else(|| "Invalid registry npm artifact: invalid version".to_owned())?;
            let resolved = artifact
                .get("resolved")
                .and_then(Value::as_str)
                .filter(|resolved| is_url(resolved))
                .ok_or_else(|| "Invalid registry npm artifact: invalid resolved URL".to_owned())?;
            let integrity = artifact
                .get("integrity")
                .and_then(Value::as_str)
                .filter(|integrity| is_sha512_integrity(integrity))
                .ok_or_else(|| "Invalid registry npm artifact: invalid integrity".to_owned())?;
            Ok(ResolvedRegistryPlugin {
                input: InstallInput {
                    source: format!("npm:{package}@{version}"),
                    r#ref: None,
                    plugin_path: None,
                },
                target: PluginUpdateTarget::Npm {
                    version: version.to_owned(),
                    resolved: resolved.to_owned(),
                    integrity: integrity.to_owned(),
                },
                artifact: RegistryArtifact::Npm {
                    package: package.to_owned(),
                },
            })
        }
        "git" => {
            let remote = artifact
                .get("remote")
                .and_then(Value::as_str)
                .filter(|remote| !remote.is_empty())
                .ok_or_else(|| "Invalid registry git artifact: invalid remote".to_owned())?;
            let commit = artifact
                .get("commit")
                .and_then(Value::as_str)
                .filter(|commit| is_hex_commit(commit))
                .ok_or_else(|| "Invalid registry git artifact: invalid commit".to_owned())?;
            if let Some(tag) = artifact.get("tag")
                && !tag.is_string()
            {
                return Err("Invalid registry git artifact: invalid tag".to_owned());
            }
            let plugin_path = match artifact.get("pluginPath") {
                None | Some(Value::Null) => None,
                Some(Value::String(path)) if !path.is_empty() && !path.contains(['\\', ':']) => {
                    Some(path.clone())
                }
                Some(_) => {
                    return Err("Invalid registry git artifact: invalid pluginPath".to_owned());
                }
            };
            Ok(ResolvedRegistryPlugin {
                input: InstallInput {
                    source: format!("git:{remote}"),
                    r#ref: Some(commit.to_owned()),
                    plugin_path: plugin_path.clone(),
                },
                target: PluginUpdateTarget::Git {
                    commit: commit.to_owned(),
                },
                artifact: RegistryArtifact::Git {
                    remote: remote.to_owned(),
                    plugin_path,
                },
            })
        }
        _ => Err("Invalid registry plugin artifact kind".to_owned()),
    }
}

pub(crate) fn assert_registry_artifact_identity(
    identity: &PluginSourceIdentity,
    artifact: &RegistryArtifact,
) -> Result<(), String> {
    let matches = match (identity, artifact) {
        (
            PluginSourceIdentity::Npm {
                package_name,
                plugin_path,
                ..
            },
            RegistryArtifact::Npm { package },
        ) => package_name == package && plugin_path == ".",
        (
            PluginSourceIdentity::Git {
                remote,
                plugin_path,
                ..
            },
            RegistryArtifact::Git {
                remote: artifact_remote,
                plugin_path: artifact_plugin_path,
            },
        ) => {
            *remote == redact_remote_credentials(artifact_remote)
                && plugin_path == artifact_plugin_path.as_deref().unwrap_or(".")
        }
        _ => false,
    };
    if matches {
        Ok(())
    } else {
        Err("Registry artifact source changed; reinstall to approve the new source".to_owned())
    }
}

fn npm_version_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"^\d+\.\d+\.\d+(?:-[\w.-]+)?(?:\+[\w.-]+)?$")
            .expect("npm version pattern is valid")
    })
}

fn is_sha512_integrity(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("sha512-") else {
        return false;
    };
    let trimmed = rest.trim_end_matches('=');
    !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
}

fn is_hex_commit(value: &str) -> bool {
    (40..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn published_listing_valid(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let string = |name: &str| object.get(name).and_then(Value::as_str);
    if !string("id").is_some_and(is_registry_id)
        || string("name").is_none()
        || string("description").is_none()
        || string("submittedAt").is_none()
        || string("reviewedAt").is_none()
        || string("updatedAt").is_none()
        || string("publishedAt").is_none()
    {
        return false;
    }
    let categories_valid = object
        .get("categories")
        .and_then(Value::as_array)
        .is_some_and(|categories| categories.iter().all(Value::is_string));
    let media_valid = object
        .get("media")
        .and_then(Value::as_array)
        .is_some_and(|media| media.iter().all(|item| item.as_str().is_some_and(is_url)));
    let author_valid = object
        .get("author")
        .and_then(Value::as_object)
        .and_then(|author| author.get("github"))
        .and_then(Value::as_str)
        .is_some();
    let repository_valid = object
        .get("repository")
        .and_then(Value::as_object)
        .and_then(|repository| repository.get("url"))
        .and_then(Value::as_str)
        .is_some_and(is_url);
    let artifact_valid = object
        .get("artifact")
        .and_then(Value::as_object)
        .is_some_and(registry_artifact_valid);
    categories_valid && media_valid && author_valid && repository_valid && artifact_valid
}

fn registry_artifact_valid(artifact: &serde_json::Map<String, Value>) -> bool {
    match artifact.get("kind").and_then(Value::as_str) {
        Some("npm") => {
            artifact
                .get("package")
                .and_then(Value::as_str)
                .is_some_and(is_npm_package_name)
                && artifact
                    .get("version")
                    .and_then(Value::as_str)
                    .is_some_and(|version| npm_version_pattern().is_match(version))
                && artifact
                    .get("resolved")
                    .and_then(Value::as_str)
                    .is_some_and(is_url)
                && artifact
                    .get("integrity")
                    .and_then(Value::as_str)
                    .is_some_and(is_sha512_integrity)
        }
        Some("git") => {
            artifact
                .get("remote")
                .and_then(Value::as_str)
                .is_some_and(|remote| !remote.is_empty())
                && artifact
                    .get("commit")
                    .and_then(Value::as_str)
                    .is_some_and(is_hex_commit)
                && artifact.get("tag").is_none_or(Value::is_string)
                && artifact.get("pluginPath").is_none_or(|path| {
                    path.as_str()
                        .is_some_and(|path| !path.is_empty() && !path.contains(['\\', ':']))
                })
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_curl_keeps_authorization_out_of_arguments() {
        let secret = "Bearer super-secret-token";
        let args = registry_curl_args(
            "https://registry.example/plugins/acme/example.json",
            true,
            true,
        );
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "--header" && pair[1] == "@-")
        );
        assert!(
            !args
                .iter()
                .any(|argument| argument.contains("super-secret-token"))
        );
        assert!(
            !args
                .iter()
                .any(|argument| argument.starts_with("Authorization:"))
        );
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "--header" && pair[1] == "X-Paseo-Install: 1")
        );
        assert_eq!(
            registry_curl_stdin(Some(secret)).as_deref(),
            Some("Authorization: Bearer super-secret-token\n")
        );
        let args = registry_curl_args("https://registry.example/index.json", false, false);
        assert!(!args.iter().any(|argument| argument == "@-"));
        assert!(registry_curl_stdin(None).is_none());
    }

    #[test]
    fn registry_curl_disables_curlrc_as_first_argument() {
        for has_authorization in [true, false] {
            for install_intent in [true, false] {
                let args = registry_curl_args(
                    "https://registry.example/plugins/acme/example.json",
                    has_authorization,
                    install_intent,
                );
                assert_eq!(
                    args.first().map(String::as_str),
                    Some("-q"),
                    "curl must be started with -q as argv[0] (has_authorization={has_authorization})"
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fetch_registry_process_boundary_keeps_secret_in_stdin_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let argv_path = dir.path().join("argv.txt");
        let stdin_path = dir.path().join("stdin.txt");
        let script_path = dir.path().join("fake-curl.sh");
        let script = format!(
            "#!/bin/sh\n: > '{argv}'\nfor arg in \"$@\"; do printf '%s\\n' \"$arg\" >> '{argv}'; done\ncat > '{stdin}'\nprintf '{{\"plugins\":[]}}\\n__PASEO_STATUS__200'\n",
            argv = argv_path.display(),
            stdin = stdin_path.display(),
        );
        std::fs::write(&script_path, script).unwrap();
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let secret = "Bearer boundary-secret-token";
        let response = fetch_registry_with_curl(
            &script_path,
            "https://registry.example/plugins/acme/example.json",
            Some(secret),
            true,
        )
        .await
        .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, r#"{"plugins":[]}"#);

        let argv_text = std::fs::read_to_string(&argv_path).unwrap();
        let argv: Vec<&str> = argv_text.lines().collect();
        assert_eq!(
            argv.first().copied(),
            Some("-q"),
            "process argv must start with -q: {argv:?}"
        );
        assert!(
            !argv
                .iter()
                .any(|argument| argument.contains("boundary-secret-token")),
            "secret leaked into argv: {argv:?}"
        );
        assert!(
            !argv
                .iter()
                .any(|argument| argument.starts_with("Authorization:")),
            "Authorization header leaked into argv: {argv:?}"
        );
        assert!(
            argv.windows(2)
                .any(|pair| pair[0] == "--header" && pair[1] == "@-")
        );

        let stdin_text = std::fs::read_to_string(&stdin_path).unwrap();
        assert_eq!(stdin_text, format!("Authorization: {secret}\n"));
    }

    #[tokio::test]
    async fn fetch_registry_delivers_authorization_header_from_stdin() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buffer = Vec::new();
            let mut chunk = [0_u8; 1024];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => {
                        buffer.extend_from_slice(&chunk[..count]);
                        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let request = String::from_utf8_lossy(&buffer).into_owned();
            let body = r#"{"id":"acme/example"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
            request
        });
        let url = format!("http://{address}/plugins/acme/example.json");
        let response = fetch_registry(&url, Some("Bearer stdin-secret"), false)
            .await
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, r#"{"id":"acme/example"}"#);
        let request = handle.join().unwrap();
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer stdin-secret\r\n"),
            "request did not carry Authorization header: {request:?}"
        );
        assert!(request.starts_with("GET /plugins/acme/example.json HTTP/"));
    }
}
