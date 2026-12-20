// Managed-source acquisition, revision tracking, updates and registry browsing,
// ported from upstream managed-source.ts (packages/server/src/server/plugins).
// Managed-source update and registry-browsing entry points are kept here for the
// follow-up RPC wiring; the module ports upstream managed-source.ts as a unit.
#![allow(dead_code)]

mod npm;
mod registry;

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use paseo_core::paths::resolve_path_string;
use paseo_core::{ensure_private_directory, write_private_file_atomic};
use paseo_protocol::{
    PluginInstallation, PluginListingDetail, PluginListingIndex, PluginRegistryIdentity,
    PluginSourceIdentity, PluginUpdatePreviewOutcome,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub(crate) use registry::{RegistryOptions, parse_registry_reference};

use registry::{assert_registry_artifact_identity, resolve_registry_plugin};

const GIT_TIMEOUT: Duration = Duration::from_secs(120);
const GIT_ENV_KEY: &str = "GIT_TERMINAL_PROMPT";

#[derive(Clone, Debug, Default)]
pub(crate) struct ManagedSourceOptions {
    pub npm: Option<PathBuf>,
    pub registry: RegistryOptions,
}

#[derive(Clone, Debug)]
pub(crate) struct InstallInput {
    pub source: String,
    pub r#ref: Option<String>,
    pub plugin_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum ManagedPluginRecord {
    Git {
        remote: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        registry: Option<PluginRegistryIdentity>,
    },
    Npm {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        registry: Option<PluginRegistryIdentity>,
    },
}

impl<'de> Deserialize<'de> for ManagedPluginRecord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        parse_record(&value).map_err(serde::de::Error::custom)
    }
}

fn parse_record(value: &Value) -> Result<ManagedPluginRecord, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "managed plugin record must be an object".to_owned())?;
    let registry = match object.get("registry") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            serde_json::from_value::<PluginRegistryIdentity>(value.clone())
                .map_err(|error| format!("invalid managed plugin registry: {error}"))?,
        ),
    };
    let kind = match object.get("kind") {
        None | Some(Value::Null) => None,
        Some(Value::String(kind)) => Some(kind.as_str()),
        Some(_) => return Err("invalid managed plugin record kind".to_owned()),
    };
    match kind.unwrap_or("git") {
        "git" => {
            let remote = object
                .get("remote")
                .and_then(Value::as_str)
                .filter(|remote| !remote.is_empty())
                .ok_or_else(|| "invalid managed git plugin record: missing remote".to_owned())?;
            Ok(ManagedPluginRecord::Git {
                remote: remote.to_owned(),
                registry,
            })
        }
        "npm" => Ok(ManagedPluginRecord::Npm { registry }),
        other => Err(format!("invalid managed plugin record kind: {other}")),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ManagedPluginCandidate {
    pub build: Option<Vec<Vec<String>>>,
    pub default_id: String,
    pub directory: PathBuf,
    pub record: ManagedPluginRecord,
    pub version_root: PathBuf,
    pub target: Option<PluginUpdateTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum PluginUpdateTarget {
    Git {
        commit: String,
    },
    Npm {
        version: String,
        resolved: String,
        integrity: String,
    },
}

impl PluginUpdateTarget {
    fn kind(&self) -> &'static str {
        match self {
            Self::Git { .. } => "git",
            Self::Npm { .. } => "npm",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum PluginUpdateSelection {
    Git {
        #[serde(rename = "ref")]
        r#ref: String,
    },
    Npm {
        version: String,
    },
}

impl PluginUpdateSelection {
    fn kind(&self) -> &'static str {
        match self {
            Self::Git { .. } => "git",
            Self::Npm { .. } => "npm",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PluginUpdateExpected {
    pub identity: PluginSourceIdentity,
    pub installation_root: String,
    pub revision: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PluginUpdateProposal {
    pub id: String,
    pub expected: PluginUpdateExpected,
    pub target: PluginUpdateTarget,
}

#[derive(Clone, Debug)]
pub(crate) struct PluginUpdatePreview {
    pub id: String,
    pub outcome: PluginUpdatePreviewOutcome,
    pub current: PluginInstallation,
    pub target: Option<PluginUpdateTarget>,
    pub links: Vec<String>,
    pub proposal: Option<PluginUpdateProposal>,
}

struct OwnedLocation {
    version_root: PathBuf,
    source_root: PathBuf,
    identity: PluginSourceIdentity,
}

pub(crate) struct ManagedPluginSources {
    root: PathBuf,
    metadata_path: PathBuf,
    records: Mutex<BTreeMap<String, ManagedPluginRecord>>,
    options: ManagedSourceOptions,
}

impl ManagedPluginSources {
    pub(crate) fn load(
        paseo_home: &Path,
        mut options: ManagedSourceOptions,
    ) -> Result<Self, String> {
        // Resolve the default registry once so browsing, installation and saved registry
        // identities all use the same configured or environment-selected registry.
        options.registry.default_url = Some(registry::default_registry_url(&options.registry));
        let root = PathBuf::from(resolve_path_string(
            &paseo_home.join("plugins").to_string_lossy(),
        ));
        let metadata_path = root.join("sources.json");
        let records = if metadata_path.exists() {
            let text = std::fs::read_to_string(&metadata_path)
                .map_err(|error| format!("failed to read plugin sources.json: {error}"))?;
            parse_records(&text)?
        } else {
            BTreeMap::new()
        };
        Ok(Self {
            root,
            metadata_path,
            records: Mutex::new(records),
            options,
        })
    }

    fn record(&self, plugin_id: &str) -> Option<ManagedPluginRecord> {
        self.records
            .lock()
            .expect("plugin source records mutex poisoned")
            .get(plugin_id)
            .cloned()
    }

    fn locate(
        &self,
        plugin_id: &str,
        configured_path: &str,
        record: Option<&ManagedPluginRecord>,
    ) -> Result<OwnedLocation, String> {
        let Some(record) = record.cloned().or_else(|| self.record(plugin_id)) else {
            return Err(format!("Plugin is a local directory: {plugin_id}"));
        };
        let plugin_root = self.root.join(plugin_id);
        let resolved = PathBuf::from(resolve_path_string(configured_path));
        let relative = resolved.strip_prefix(&plugin_root).map_err(|_| {
            format!("Plugin directory is outside its managed installation: {plugin_id}")
        })?;
        let parts: Vec<&str> = relative
            .components()
            .filter_map(|component| match component {
                std::path::Component::Normal(part) => part.to_str(),
                _ => None,
            })
            .collect();
        let first = parts.first().copied().unwrap_or("");
        let version_id = match record {
            ManagedPluginRecord::Git { .. } => strip_legacy_commit_prefix(first),
            ManagedPluginRecord::Npm { .. } => first,
        };
        if !is_uuid(version_id) {
            return Err(format!(
                "Plugin directory is outside its managed installation: {plugin_id}"
            ));
        }
        let version_root = plugin_root.join(first);
        match record {
            ManagedPluginRecord::Git { remote, registry } => {
                if parts.get(1).copied() != Some("checkout") {
                    return Err(format!("Invalid Git installation directory: {plugin_id}"));
                }
                let plugin_path = if parts.len() > 2 {
                    parts[2..].join("/")
                } else {
                    ".".to_owned()
                };
                Ok(OwnedLocation {
                    source_root: version_root.join("checkout"),
                    version_root,
                    identity: PluginSourceIdentity::Git {
                        remote: redact_remote_credentials(&remote),
                        plugin_path,
                        registry,
                    },
                })
            }
            ManagedPluginRecord::Npm { registry } => {
                if parts.get(1).copied() != Some("node_modules") || parts.get(2).is_none() {
                    return Err(format!("Invalid npm installation directory: {plugin_id}"));
                }
                let package_parts = if parts[2].starts_with('@') { 2 } else { 1 };
                if parts.len() < 2 + package_parts {
                    return Err(format!("Invalid npm installation directory: {plugin_id}"));
                }
                let package_name = parts[2..2 + package_parts].join("/");
                if !npm::is_npm_source(&package_name) {
                    return Err(format!("Invalid npm package directory: {plugin_id}"));
                }
                let plugin_path = if parts.len() > 2 + package_parts {
                    parts[2 + package_parts..].join("/")
                } else {
                    ".".to_owned()
                };
                Ok(OwnedLocation {
                    source_root: version_root.join("node_modules").join(&package_name),
                    version_root,
                    identity: PluginSourceIdentity::Npm {
                        package_name,
                        plugin_path,
                        registry,
                    },
                })
            }
        }
    }

    pub(crate) async fn describe(
        &self,
        plugin_id: &str,
        configured_path: &str,
    ) -> Result<PluginInstallation, String> {
        if self.record(plugin_id).is_none() {
            return Ok(PluginInstallation {
                identity: PluginSourceIdentity::Directory {
                    path: resolve_path_string(configured_path),
                },
                current_revision: None,
            });
        }
        let location = self.locate(plugin_id, configured_path, None)?;
        let identity = location.identity.clone();
        match self.revision(&location, configured_path).await {
            Ok(revision) => Ok(PluginInstallation {
                identity,
                current_revision: Some(revision),
            }),
            Err(_) => Ok(PluginInstallation {
                identity,
                current_revision: None,
            }),
        }
    }

    async fn revision(
        &self,
        location: &OwnedLocation,
        configured_path: &str,
    ) -> Result<String, String> {
        assert_real_containment(&self.root, &location.version_root)?;
        assert_real_containment(&location.version_root, Path::new(configured_path))?;
        match &location.identity {
            PluginSourceIdentity::Npm { package_name, .. } => {
                npm::read_npm_artifact(&location.version_root, package_name)
                    .map(|artifact| artifact.version)
            }
            PluginSourceIdentity::Git { .. } => rev_parse(&location.source_root, "HEAD").await,
            PluginSourceIdentity::Directory { .. } => {
                Err("directory installations have no managed revision".to_owned())
            }
        }
    }

    pub(crate) async fn prepare_install(
        &self,
        input: InstallInput,
        target: Option<PluginUpdateTarget>,
    ) -> Result<ManagedPluginCandidate, String> {
        if let Some(registry) =
            parse_registry_reference(&input.source, self.options.registry.default_url.as_deref())
        {
            if input.r#ref.is_some() {
                return Err(
                    "Registry installs pin the reviewed revision. Drop --ref, or install from an explicit github:owner/repository source to choose a revision."
                        .to_owned(),
                );
            }
            if input.plugin_path.is_some() {
                return Err(
                    "Registry sources use their reviewed artifact path and revision".to_owned(),
                );
            }
            let resolved = resolve_registry_plugin(&registry, &self.options.registry, true).await?;
            let mut candidate =
                Box::pin(self.prepare_install(resolved.input, Some(resolved.target))).await?;
            match &mut candidate.record {
                ManagedPluginRecord::Git { registry: slot, .. }
                | ManagedPluginRecord::Npm { registry: slot } => {
                    *slot = Some(registry);
                }
            }
            return Ok(candidate);
        }
        let plugin_path = normalize_plugin_path(input.plugin_path.as_deref())?;
        let version_root = self.create_staging_root()?;
        let result = self
            .prepare_into_staging(&input, &plugin_path, &version_root, target.as_ref())
            .await;
        match result {
            Ok(mut candidate) => {
                candidate.target = target;
                Ok(candidate)
            }
            Err(error) => {
                let _ = remove_tree(&version_root).await;
                Err(error)
            }
        }
    }

    async fn prepare_into_staging(
        &self,
        input: &InstallInput,
        plugin_path: &str,
        version_root: &Path,
        target: Option<&PluginUpdateTarget>,
    ) -> Result<ManagedPluginCandidate, String> {
        let (record, source_root) = if npm::is_npm_source(&input.source) {
            if input.r#ref.is_some() {
                return Err(
                    "Plugin --ref is only valid for Git sources; use npm:package@version for npm"
                        .to_owned(),
                );
            }
            let npm_target = match target {
                Some(PluginUpdateTarget::Npm {
                    version,
                    resolved,
                    integrity,
                }) => Some(npm::NpmArtifact {
                    version: version.clone(),
                    resolved: resolved.clone(),
                    integrity: integrity.clone(),
                }),
                _ => None,
            };
            let acquired = npm::acquire_npm(
                &input.source,
                version_root,
                npm_target.as_ref(),
                self.options.npm.as_deref(),
            )
            .await?;
            (
                ManagedPluginRecord::Npm { registry: None },
                version_root
                    .join("node_modules")
                    .join(&acquired.package_name),
            )
        } else {
            let remote = normalize_git_source(&input.source)?;
            let source_root = version_root.join("checkout");
            clone(&remote, &source_root).await?;
            let commit = resolve_requested_ref(&source_root, input.r#ref.as_deref()).await?;
            if let Some(PluginUpdateTarget::Git {
                commit: expected, ..
            }) = target
                && *expected != commit
            {
                return Err("Git target changed since review".to_owned());
            }
            checkout(&remote, &source_root, &commit).await?;
            (
                ManagedPluginRecord::Git {
                    remote,
                    registry: None,
                },
                source_root,
            )
        };
        let directory = PathBuf::from(resolve_path_string(
            &source_root.join(plugin_path).to_string_lossy(),
        ));
        assert_plugin_path(&source_root, &directory)?;
        assert_real_containment(&source_root, &directory)?;
        let manifest_directory = directory.clone();
        let manifest = tokio::task::spawn_blocking(move || {
            paseo_plugin_compiler::read_directory_manifest(&manifest_directory, None)
        })
        .await
        .map_err(|error| format!("plugin manifest task failed: {error}"))?
        .map_err(|error| error.to_string())?;
        Ok(ManagedPluginCandidate {
            build: manifest.build,
            default_id: manifest.id.as_str().to_owned(),
            directory,
            record,
            version_root: version_root.to_path_buf(),
            target: None,
        })
    }

    /// Runs manifest `build` commands in the staging candidate directory, matching
    /// upstream `runPluginBuild`: sequential argv commands without a shell, inherited
    /// environment, no timeout, and the last 64 KiB of each output stream retained for
    /// logging and failure messages.
    pub(crate) async fn run_build(&self, candidate: &ManagedPluginCandidate) -> Result<(), String> {
        let Some(commands) = candidate.build.as_deref() else {
            return Ok(());
        };
        for command in commands {
            let Some((program, args)) = command.split_first() else {
                return Err("Plugin build command is empty".to_owned());
            };
            tracing::info!(
                directory = %candidate.directory.display(),
                ?command,
                "Running plugin build command"
            );
            let mut process = tokio::process::Command::new(program);
            paseo_core::bounded_command::configure_background_command(process.as_std_mut());
            process
                .args(args)
                .current_dir(&candidate.directory)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let child = process.spawn().map_err(|error| {
                format!(
                    "Plugin build command failed to start: {}\n{error}",
                    format_build_command(command)
                )
            })?;
            let output = child.wait_with_output().await.map_err(|error| {
                format!(
                    "Plugin build command failed to start: {}\n{error}",
                    format_build_command(command)
                )
            })?;
            let stdout = build_output_tail(&output.stdout);
            let stderr = build_output_tail(&output.stderr);
            if !stdout.is_empty() {
                tracing::info!(
                    directory = %candidate.directory.display(),
                    ?command,
                    output = %stdout,
                    "Plugin build stdout"
                );
            }
            if !stderr.is_empty() {
                tracing::info!(
                    directory = %candidate.directory.display(),
                    ?command,
                    output = %stderr,
                    "Plugin build stderr"
                );
            }
            let exit_code = output.status.code();
            if exit_code != Some(0) {
                return Err(format!(
                    "Plugin build command failed (exit {}): {}{}",
                    exit_code.map_or_else(|| "null".to_owned(), |code| code.to_string()),
                    format_build_command(command),
                    format_build_output(&stdout, &stderr)
                ));
            }
        }
        Ok(())
    }

    pub(crate) async fn place(
        &self,
        plugin_id: &str,
        candidate: &ManagedPluginCandidate,
    ) -> Result<ManagedPluginCandidate, String> {
        let plugin_root = self.root.join(plugin_id);
        ensure_private_directory(&plugin_root)
            .map_err(|error| format!("failed to create plugin directory: {error}"))?;
        assert_real_containment(&self.root, &plugin_root)?;
        let version_root = plugin_root.join(Uuid::new_v4().to_string());
        let relative_directory = candidate
            .directory
            .strip_prefix(&candidate.version_root)
            .map_err(|_| "candidate directory is outside its version root".to_owned())?
            .to_path_buf();
        let source = candidate.version_root.clone();
        let destination = version_root.clone();
        tokio::task::spawn_blocking(move || std::fs::rename(&source, &destination))
            .await
            .map_err(|error| format!("plugin placement task failed: {error}"))?
            .map_err(|error| format!("failed to place plugin installation: {error}"))?;
        Ok(ManagedPluginCandidate {
            build: candidate.build.clone(),
            default_id: candidate.default_id.clone(),
            directory: version_root.join(relative_directory),
            record: candidate.record.clone(),
            version_root,
            target: candidate.target.clone(),
        })
    }

    pub(crate) async fn preview(
        &self,
        plugin_id: &str,
        configured_path: &str,
        selection: Option<&PluginUpdateSelection>,
    ) -> Result<PluginUpdatePreview, String> {
        let current = self.describe(plugin_id, configured_path).await?;
        if matches!(current.identity, PluginSourceIdentity::Directory { .. }) {
            if selection.is_some() {
                return Err(format!("Plugin is a local directory: {plugin_id}"));
            }
            return Ok(PluginUpdatePreview {
                id: plugin_id.to_owned(),
                outcome: PluginUpdatePreviewOutcome::Local,
                current,
                target: None,
                links: Vec::new(),
                proposal: None,
            });
        }
        let Some(current_revision) = current.current_revision.clone() else {
            return Err(format!(
                "Installed revision is unavailable for {plugin_id}; restore its acquisition artifacts before updating"
            ));
        };
        if let Some(selection) = selection
            && selection.kind() != identity_kind(&current.identity)
        {
            return Err(format!(
                "Update target does not match the {} source: {plugin_id}",
                identity_kind(&current.identity)
            ));
        }
        let location = self.locate(plugin_id, configured_path, None)?;
        let (target, outcome) = match &current.identity {
            PluginSourceIdentity::Git {
                registry: Some(registry),
                ..
            }
            | PluginSourceIdentity::Npm {
                registry: Some(registry),
                ..
            } => {
                if selection.is_some() {
                    return Err("Registry updates use only the reviewed registry pin".to_owned());
                }
                let resolved =
                    resolve_registry_plugin(registry, &self.options.registry, false).await?;
                assert_registry_artifact_identity(&current.identity, &resolved.artifact)?;
                let outcome = match &resolved.target {
                    PluginUpdateTarget::Npm { version, .. } => {
                        npm_update_outcome(version, &current_revision, selection)?
                    }
                    PluginUpdateTarget::Git { commit } => {
                        git_update_outcome(
                            &location.source_root,
                            commit,
                            &current_revision,
                            selection,
                        )
                        .await?
                    }
                };
                (resolved.target, outcome)
            }
            PluginSourceIdentity::Npm { package_name, .. } => {
                let selector = match selection {
                    Some(PluginUpdateSelection::Npm { version }) => version.as_str(),
                    _ => "latest",
                };
                let resolved = npm::resolve_npm(
                    package_name,
                    selector,
                    &self.root,
                    self.options.npm.as_deref(),
                )
                .await?;
                let outcome = npm_update_outcome(&resolved.version, &current_revision, selection)?;
                (
                    PluginUpdateTarget::Npm {
                        version: resolved.version,
                        resolved: resolved.resolved,
                        integrity: resolved.integrity,
                    },
                    outcome,
                )
            }
            PluginSourceIdentity::Git { .. } => {
                let Some(ManagedPluginRecord::Git { remote, .. }) = self.record(plugin_id) else {
                    return Err("Git source is no longer configured".to_owned());
                };
                let requested_ref = match selection {
                    Some(PluginUpdateSelection::Git { r#ref }) => Some(r#ref.as_str()),
                    _ => None,
                };
                let commit = resolve_remote_commit(&remote, &self.root, requested_ref).await?;
                let outcome = git_update_outcome(
                    &location.source_root,
                    &commit,
                    &current_revision,
                    selection,
                )
                .await?;
                (PluginUpdateTarget::Git { commit }, outcome)
            }
            PluginSourceIdentity::Directory { .. } => unreachable!("directory handled above"),
        };
        let links = review_links(&current, &target);
        let proposal =
            (outcome == PluginUpdatePreviewOutcome::Update).then(|| PluginUpdateProposal {
                id: plugin_id.to_owned(),
                expected: PluginUpdateExpected {
                    identity: current.identity.clone(),
                    installation_root: location.version_root.to_string_lossy().into_owned(),
                    revision: current_revision.clone(),
                },
                target: target.clone(),
            });
        Ok(PluginUpdatePreview {
            id: plugin_id.to_owned(),
            outcome,
            current,
            target: Some(target),
            links,
            proposal,
        })
    }

    pub(crate) async fn assert_current(
        &self,
        proposal: &PluginUpdateProposal,
        configured_path: &str,
    ) -> Result<(), String> {
        let current = self.describe(&proposal.id, configured_path).await?;
        let location = self.locate(&proposal.id, configured_path, None)?;
        if current.identity != proposal.expected.identity
            || current.current_revision.as_deref() != Some(proposal.expected.revision.as_str())
            || location.version_root.to_string_lossy() != proposal.expected.installation_root
        {
            return Err(format!(
                "Plugin {} changed since review; check again",
                proposal.id
            ));
        }
        if proposal.target.kind() != identity_kind(&current.identity) {
            return Err("Update target does not match the installed source".to_owned());
        }
        Ok(())
    }

    pub(crate) async fn prepare_update(
        &self,
        proposal: &PluginUpdateProposal,
        configured_path: &str,
    ) -> Result<ManagedPluginCandidate, String> {
        self.assert_current(proposal, configured_path).await?;
        let identity = self.locate(&proposal.id, configured_path, None)?.identity;
        let record = self.record(&proposal.id);
        if let Some(registry) = registry_from_identity(&identity) {
            let resolved = resolve_registry_plugin(registry, &self.options.registry, false).await?;
            assert_registry_artifact_identity(&identity, &resolved.artifact)?;
            if resolved.target != proposal.target {
                return Err("Registry pin changed since review; check again".to_owned());
            }
            let mut candidate = self
                .prepare_install(resolved.input, Some(proposal.target.clone()))
                .await?;
            match &mut candidate.record {
                ManagedPluginRecord::Git { registry: slot, .. }
                | ManagedPluginRecord::Npm { registry: slot } => {
                    *slot = Some(registry.clone());
                }
            }
            return Ok(candidate);
        }
        match (&identity, &record, &proposal.target) {
            (
                PluginSourceIdentity::Git { plugin_path, .. },
                Some(ManagedPluginRecord::Git { remote, .. }),
                PluginUpdateTarget::Git { commit },
            ) => {
                self.prepare_install(
                    InstallInput {
                        source: format!("git:{remote}"),
                        r#ref: Some(commit.clone()),
                        plugin_path: Some(plugin_path.clone()),
                    },
                    Some(proposal.target.clone()),
                )
                .await
            }
            (
                PluginSourceIdentity::Npm {
                    package_name,
                    plugin_path,
                    ..
                },
                _,
                PluginUpdateTarget::Npm { version, .. },
            ) => {
                self.prepare_install(
                    InstallInput {
                        source: format!("npm:{package_name}@{version}"),
                        r#ref: None,
                        plugin_path: Some(plugin_path.clone()),
                    },
                    Some(proposal.target.clone()),
                )
                .await
            }
            _ => Err("Update target does not match the installed source".to_owned()),
        }
    }

    pub(crate) async fn verify_candidate(
        &self,
        plugin_id: &str,
        candidate: &ManagedPluginCandidate,
        target: Option<&PluginUpdateTarget>,
    ) -> Result<(), String> {
        let target = target.or(candidate.target.as_ref());
        let candidate_directory = candidate.directory.to_string_lossy();
        let location = self.locate(plugin_id, &candidate_directory, Some(&candidate.record))?;
        let revision = self.revision(&location, &candidate_directory).await?;
        if let Some(PluginUpdateTarget::Git { commit }) = target
            && revision != *commit
        {
            return Err("Preparation changed the reviewed Git commit".to_owned());
        }
        if let Some(PluginUpdateTarget::Npm {
            version,
            resolved,
            integrity,
        }) = target
            && let PluginSourceIdentity::Npm { package_name, .. } = &location.identity
        {
            let installed = npm::read_npm_artifact(&location.version_root, package_name)?;
            let target = npm::NpmArtifact {
                version: version.clone(),
                resolved: resolved.clone(),
                integrity: integrity.clone(),
            };
            if !npm::is_same_npm_artifact(&installed, &target) {
                return Err("Preparation changed the reviewed npm artifact".to_owned());
            }
        }
        Ok(())
    }

    pub(crate) async fn remove_version(
        &self,
        plugin_id: &str,
        configured_path: &str,
    ) -> Result<(), String> {
        let location = self.locate(plugin_id, configured_path, None)?;
        if let Some(parent) = location.version_root.parent() {
            assert_real_containment(&self.root, parent)?;
        }
        remove_tree(&location.version_root).await
    }

    pub(crate) async fn discard(&self, candidate: &ManagedPluginCandidate) {
        let _ = remove_tree(&candidate.version_root).await;
    }

    pub(crate) fn commit(
        &self,
        plugin_id: &str,
        record: ManagedPluginRecord,
    ) -> Result<(), String> {
        let mut next = self
            .records
            .lock()
            .expect("plugin source records mutex poisoned")
            .clone();
        next.insert(plugin_id.to_owned(), record);
        self.write_records(&next)?;
        *self
            .records
            .lock()
            .expect("plugin source records mutex poisoned") = next;
        Ok(())
    }

    pub(crate) async fn remove(&self, plugin_id: &str) -> Result<(), String> {
        if self.record(plugin_id).is_none() {
            return Ok(());
        }
        let plugin_root = self.root.join(plugin_id);
        if plugin_root.exists() {
            assert_real_containment(&self.root, &plugin_root)?;
            remove_tree(&plugin_root).await?;
        }
        let mut next = self
            .records
            .lock()
            .expect("plugin source records mutex poisoned")
            .clone();
        next.remove(plugin_id);
        self.write_records(&next)?;
        *self
            .records
            .lock()
            .expect("plugin source records mutex poisoned") = next;
        Ok(())
    }

    pub(crate) async fn list_registry(&self) -> Result<PluginListingIndex, String> {
        registry::list_registry_plugins(&self.options.registry).await
    }

    pub(crate) async fn get_registry_plugin(
        &self,
        id: &str,
    ) -> Result<PluginListingDetail, String> {
        registry::get_registry_plugin(id, &self.options.registry).await
    }

    fn create_staging_root(&self) -> Result<PathBuf, String> {
        let staging_root = self.root.join(".staging").join(Uuid::new_v4().to_string());
        ensure_private_directory(&staging_root)
            .map_err(|error| format!("failed to create plugin staging directory: {error}"))?;
        assert_real_containment(&self.root, &staging_root)?;
        Ok(staging_root)
    }

    fn write_records(&self, records: &BTreeMap<String, ManagedPluginRecord>) -> Result<(), String> {
        let mut data = serde_json::to_string_pretty(records)
            .map_err(|error| format!("failed to serialize plugin sources: {error}"))?;
        data.push('\n');
        write_private_file_atomic(&self.metadata_path, data)
            .map_err(|error| format!("failed to write plugin sources.json: {error}"))
    }
}

fn parse_records(text: &str) -> Result<BTreeMap<String, ManagedPluginRecord>, String> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| format!("Invalid plugin sources.json: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "Invalid plugin sources.json: expected an object".to_owned())?;
    let mut records = BTreeMap::new();
    for (plugin_id, record) in object {
        if paseo_protocol::PluginId::new(plugin_id).is_err() {
            return Err(format!(
                "Invalid plugin sources.json: invalid plugin id {plugin_id}"
            ));
        }
        records.insert(
            plugin_id.clone(),
            parse_record(record).map_err(|error| {
                format!("Invalid plugin sources.json entry {plugin_id}: {error}")
            })?,
        );
    }
    Ok(records)
}

fn registry_from_identity(identity: &PluginSourceIdentity) -> Option<&PluginRegistryIdentity> {
    match identity {
        PluginSourceIdentity::Git { registry, .. } | PluginSourceIdentity::Npm { registry, .. } => {
            registry.as_ref()
        }
        PluginSourceIdentity::Directory { .. } => None,
    }
}

fn identity_kind(identity: &PluginSourceIdentity) -> &'static str {
    match identity {
        PluginSourceIdentity::Directory { .. } => "directory",
        PluginSourceIdentity::Git { .. } => "git",
        PluginSourceIdentity::Npm { .. } => "npm",
    }
}

fn strip_legacy_commit_prefix(name: &str) -> &str {
    let bytes = name.as_bytes();
    if bytes.len() > 13
        && bytes[..12]
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
        && bytes[12] == b'-'
    {
        &name[13..]
    } else {
        name
    }
}

fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 8 | 13 | 18 | 23) {
            if *byte != b'-' {
                return false;
            }
        } else if !(byte.is_ascii_digit() || (b'a'..=b'f').contains(byte)) {
            return false;
        }
    }
    true
}

fn assert_real_containment(root: &Path, directory: &Path) -> Result<(), String> {
    let real_root = std::fs::canonicalize(root)
        .map_err(|error| format!("failed to resolve {}: {error}", root.display()))?;
    let real_directory = std::fs::canonicalize(directory)
        .map_err(|error| format!("failed to resolve {}: {error}", directory.display()))?;
    if !real_directory.starts_with(&real_root) {
        return Err(format!(
            "Path {} is outside {}",
            directory.display(),
            root.display()
        ));
    }
    Ok(())
}

fn assert_plugin_path(checkout_root: &Path, directory: &Path) -> Result<(), String> {
    if !directory.starts_with(checkout_root) {
        return Err("Plugin path escapes the repository".to_owned());
    }
    Ok(())
}

fn normalize_plugin_path(plugin_path: Option<&str>) -> Result<String, String> {
    let Some(plugin_path) = plugin_path.filter(|path| !path.is_empty() && *path != ".") else {
        return Ok(".".to_owned());
    };
    let bytes = plugin_path.as_bytes();
    if plugin_path.starts_with('/')
        || plugin_path.starts_with('\\')
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
    {
        return Err("Plugin path must be relative to the repository".to_owned());
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in plugin_path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err("Plugin path must stay inside the repository".to_owned());
                }
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        Ok(".".to_owned())
    } else {
        Ok(parts.join("/"))
    }
}

fn normalize_git_source(source: &str) -> Result<String, String> {
    let expands_shorthand = source.starts_with("github:") || source.starts_with("git:");
    let mut source = source.to_owned();
    if let Some(shorthand) = source.strip_prefix("github:").map(str::to_owned) {
        if owner_repository(&shorthand).is_none() {
            return Err("Use github:owner/repository for a GitHub plugin source".to_owned());
        }
        source = shorthand;
    } else if source.starts_with("git:") && !source.starts_with("git://") {
        source = source[4..].to_owned();
    }
    if expands_shorthand && let Some((owner, repository)) = owner_repository(&source) {
        let repository = repository.strip_suffix(".git").unwrap_or(repository);
        return Ok(format!("https://github.com/{owner}/{repository}.git"));
    }
    if is_git_url(&source) || is_scp_style(&source) {
        return Ok(source);
    }
    Err(format!(
        "Plugin source is neither an existing directory nor a Git URL: {source}"
    ))
}

fn owner_repository(value: &str) -> Option<(&str, &str)> {
    let (owner, repository) = value.split_once('/')?;
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    };
    (valid(owner) && valid(repository) && !repository.contains('/')).then_some((owner, repository))
}

fn is_git_url(value: &str) -> bool {
    ["https://", "http://", "ssh://", "git://", "file://"]
        .iter()
        .any(|prefix| value.starts_with(prefix))
}

fn is_scp_style(value: &str) -> bool {
    let Some((user, rest)) = value.split_once('@') else {
        return false;
    };
    if user.is_empty()
        || user
            .chars()
            .any(|character| character == '/' || character.is_whitespace())
    {
        return false;
    }
    let Some((host, path)) = rest.split_once(':') else {
        return false;
    };
    !host.is_empty() && !host.chars().any(char::is_whitespace) && !path.is_empty()
}

pub(super) fn redact_remote_credentials(remote: &str) -> String {
    if !is_git_url(remote) {
        return remote.to_owned();
    }
    let Some((scheme, rest)) = remote.split_once("://") else {
        return remote.to_owned();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else {
        return remote.to_owned();
    };
    format!(
        "{scheme}://{}{}",
        &authority[at + 1..],
        &rest[authority_end..]
    )
}

fn url_credentials(remote: &str) -> Vec<String> {
    if !is_git_url(remote) {
        return Vec::new();
    }
    let Some((_, rest)) = remote.split_once("://") else {
        return Vec::new();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else {
        return Vec::new();
    };
    let userinfo = &authority[..at];
    match userinfo.split_once(':') {
        Some((username, password)) => {
            let mut credentials = Vec::new();
            if !username.is_empty() {
                credentials.push(username.to_owned());
            }
            if !password.is_empty() {
                credentials.push(password.to_owned());
            }
            credentials
        }
        None if !userinfo.is_empty() => vec![userinfo.to_owned()],
        None => Vec::new(),
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&value[index + 1..index + 3], 16)
        {
            decoded.push(byte);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn redact_remote_error(message: String, remote: &str) -> String {
    let public_remote = redact_remote_credentials(remote);
    let mut message = message.replace(remote, &public_remote);
    for credential in url_credentials(remote) {
        message = message.replace(&credential, "[redacted]");
        let decoded = percent_decode(&credential);
        if decoded != credential {
            message = message.replace(&decoded, "[redacted]");
        }
    }
    message
}

fn git_remote(remote: &str) -> (String, Vec<(String, String)>) {
    let public_remote = redact_remote_credentials(remote);
    let clone_remote = if public_remote == remote {
        remote.to_owned()
    } else {
        "https://paseo.invalid/plugin.git".to_owned()
    };
    let mut env = Vec::new();
    if clone_remote != remote {
        env.push(("GIT_CONFIG_COUNT".to_owned(), "1".to_owned()));
        env.push((
            "GIT_CONFIG_KEY_0".to_owned(),
            format!("url.{remote}.insteadOf"),
        ));
        env.push(("GIT_CONFIG_VALUE_0".to_owned(), clone_remote.clone()));
    }
    (clone_remote, env)
}

async fn clone(remote: &str, checkout_root: &Path) -> Result<(), String> {
    let parent = checkout_root
        .parent()
        .ok_or_else(|| "invalid Git checkout root".to_owned())?;
    let (clone_remote, env) = git_remote(remote);
    let args = vec![
        "clone".to_owned(),
        "--no-checkout".to_owned(),
        "--filter=blob:none".to_owned(),
        "--".to_owned(),
        clone_remote,
        checkout_root.to_string_lossy().into_owned(),
    ];
    run_git(&args, parent, &env, &[0], GIT_TIMEOUT)
        .await
        .map(|_| ())
        .map_err(|error| redact_remote_error(error, remote))
}

async fn checkout(remote: &str, checkout_root: &Path, commit: &str) -> Result<(), String> {
    let (_, env) = git_remote(remote);
    for args in [
        vec![
            "checkout".to_owned(),
            "--detach".to_owned(),
            commit.to_owned(),
        ],
        vec![
            "submodule".to_owned(),
            "update".to_owned(),
            "--init".to_owned(),
            "--recursive".to_owned(),
        ],
    ] {
        run_git(&args, checkout_root, &env, &[0], GIT_TIMEOUT)
            .await
            .map_err(|error| redact_remote_error(error, remote))?;
    }
    Ok(())
}

async fn resolve_requested_ref(
    checkout_root: &Path,
    requested_ref: Option<&str>,
) -> Result<String, String> {
    let Some(requested_ref) = requested_ref else {
        return rev_parse(checkout_root, "refs/remotes/origin/HEAD^{commit}").await;
    };
    if requested_ref.starts_with('-') {
        return Err("Plugin Git ref cannot start with '-'".to_owned());
    }
    let candidates = [
        format!("refs/remotes/origin/{requested_ref}"),
        format!("refs/tags/{requested_ref}"),
        requested_ref.to_owned(),
    ];
    for candidate in &candidates {
        if ref_exists(checkout_root, candidate).await? {
            return rev_parse(checkout_root, &format!("{candidate}^{{commit}}")).await;
        }
    }
    rev_parse(checkout_root, &format!("{requested_ref}^{{commit}}")).await
}

async fn resolve_remote_commit(
    remote: &str,
    cwd: &Path,
    requested_ref: Option<&str>,
) -> Result<String, String> {
    if let Some(requested_ref) = requested_ref {
        if requested_ref.starts_with('-') {
            return Err("Plugin Git ref cannot start with '-'".to_owned());
        }
        if is_hex_commit(requested_ref) {
            return Ok(requested_ref.to_owned());
        }
    }
    let result: Result<String, String> = async {
        let (clone_remote, env) = git_remote(remote);
        let names: Vec<String> = if let Some(requested_ref) = requested_ref {
            vec![
                format!("refs/heads/{requested_ref}"),
                format!("refs/tags/{requested_ref}^{{}}"),
                format!("refs/tags/{requested_ref}"),
                requested_ref.to_owned(),
            ]
        } else {
            vec!["HEAD".to_owned()]
        };
        let mut args = vec![
            "ls-remote".to_owned(),
            "--symref".to_owned(),
            "--".to_owned(),
            clone_remote,
        ];
        args.extend(names.iter().cloned());
        let output = run_git(&args, cwd, &env, &[0], GIT_TIMEOUT).await?;
        let entries: BTreeMap<&str, &str> = output
            .stdout
            .trim()
            .split('\n')
            .filter_map(|line| {
                let (commit, name) = line.split_once('\t')?;
                is_hex_commit(commit).then_some((name, commit))
            })
            .collect();
        for name in &names {
            if let Some(commit) = entries.get(name.as_str())
                && is_hex_commit(commit)
            {
                return Ok((*commit).to_owned());
            }
        }
        if let Some(requested_ref) = requested_ref {
            // Abbreviated commits and revision expressions are not advertised by ls-remote.
            // Resolve them in a temporary object database without touching the installed plugin.
            let staging = cwd.join(".staging").join(Uuid::new_v4().to_string());
            ensure_private_directory(&staging)
                .map_err(|error| format!("failed to create Git staging directory: {error}"))?;
            let resolution = async {
                let checkout_root = staging.join("checkout");
                clone(remote, &checkout_root).await?;
                resolve_requested_ref(&checkout_root, Some(requested_ref)).await
            }
            .await;
            let _ = remove_tree(&staging).await;
            return resolution;
        }
        Err("Cannot resolve Git default HEAD".to_owned())
    }
    .await;
    result.map_err(|error| redact_remote_error(error, remote))
}

async fn ref_exists(cwd: &Path, reference: &str) -> Result<bool, String> {
    let args = vec![
        "show-ref".to_owned(),
        "--verify".to_owned(),
        "--quiet".to_owned(),
        reference.to_owned(),
    ];
    let output = run_git(&args, cwd, &[], &[0, 1], GIT_TIMEOUT).await?;
    Ok(output.exit_code == 0)
}

async fn rev_parse(cwd: &Path, reference: &str) -> Result<String, String> {
    // Blobless clones register a promisor remote; keep revision lookups local so rev-parse
    // does not lazily fetch unadvertised commits or bypass credentialed remote rewriting.
    let args = vec![
        "rev-parse".to_owned(),
        "--verify".to_owned(),
        reference.to_owned(),
    ];
    let env = vec![("GIT_NO_LAZY_FETCH".to_owned(), "1".to_owned())];
    let output = run_git(&args, cwd, &env, &[0], GIT_TIMEOUT).await?;
    Ok(output.stdout.trim().to_owned())
}

async fn git_update_outcome(
    checkout_root: &Path,
    target_commit: &str,
    current_commit: &str,
    selection: Option<&PluginUpdateSelection>,
) -> Result<PluginUpdatePreviewOutcome, String> {
    if target_commit == current_commit {
        return Ok(PluginUpdatePreviewOutcome::Current);
    }
    if selection.is_some() {
        return Ok(PluginUpdatePreviewOutcome::Update);
    }
    let args = vec![
        "merge-base".to_owned(),
        "--is-ancestor".to_owned(),
        "--".to_owned(),
        target_commit.to_owned(),
        current_commit.to_owned(),
    ];
    let env = vec![("GIT_NO_LAZY_FETCH".to_owned(), "1".to_owned())];
    let output = run_git(&args, checkout_root, &env, &[0, 1, 128], GIT_TIMEOUT).await?;
    Ok(if output.exit_code == 0 {
        PluginUpdatePreviewOutcome::InstalledNewer
    } else {
        PluginUpdatePreviewOutcome::Update
    })
}

fn npm_update_outcome(
    version: &str,
    current: &str,
    selection: Option<&PluginUpdateSelection>,
) -> Result<PluginUpdatePreviewOutcome, String> {
    let comparison = npm::compare_npm_versions(version, current)?;
    Ok(if comparison == Ordering::Equal {
        PluginUpdatePreviewOutcome::Current
    } else if comparison == Ordering::Less && selection.is_none() {
        PluginUpdatePreviewOutcome::InstalledNewer
    } else {
        PluginUpdatePreviewOutcome::Update
    })
}

fn review_links(current: &PluginInstallation, target: &PluginUpdateTarget) -> Vec<String> {
    if let (
        PluginSourceIdentity::Npm { package_name, .. },
        PluginUpdateTarget::Npm {
            version, resolved, ..
        },
    ) = (&current.identity, target)
        && url_hostname(resolved) == Some("registry.npmjs.org")
    {
        return [current.current_revision.as_deref().unwrap_or(""), version]
            .into_iter()
            .map(|version| {
                format!(
                    "https://www.npmjs.com/package/{package_name}/v/{}",
                    encode_url_component(version)
                )
            })
            .collect();
    }
    let (PluginSourceIdentity::Git { remote, .. }, PluginUpdateTarget::Git { commit }) =
        (&current.identity, target)
    else {
        return Vec::new();
    };
    let remote = normalize_review_remote(remote);
    let Some((scheme, rest)) = remote.split_once("://") else {
        return Vec::new();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority.split('@').next_back().unwrap_or(authority);
    let hostname = host.split(':').next().unwrap_or(host);
    let path = &rest[authority_end..];
    let path = if path.is_empty() { "/" } else { path };
    let origin = format!("{scheme}://{authority}");
    if hostname == "github.com" {
        return vec![format!(
            "{origin}{path}/compare/{}...{commit}",
            current.current_revision.as_deref().unwrap_or("")
        )];
    }
    if hostname == "gitlab.com" {
        return vec![format!(
            "{origin}{path}/-/compare/{}...{commit}",
            current.current_revision.as_deref().unwrap_or("")
        )];
    }
    Vec::new()
}

fn normalize_review_remote(remote: &str) -> String {
    let mut remote = remote.to_owned();
    if let Some(rest) = remote.strip_prefix("git@") {
        if let Some((host, path)) = rest.split_once(':') {
            remote = format!("https://{host}/{path}");
        }
    } else if let Some(rest) = remote.strip_prefix("ssh://") {
        let rest = rest.strip_prefix("git@").unwrap_or(rest);
        remote = format!("https://{rest}");
    }
    remote.strip_suffix(".git").unwrap_or(&remote).to_owned()
}

fn url_hostname(value: &str) -> Option<&str> {
    let (_, rest) = value.split_once("://")?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    Some(host.split(':').next().unwrap_or(host))
}

fn encode_url_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn is_hex_commit(value: &str) -> bool {
    (40..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) struct ProcessOutput {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

pub(super) enum ProcessFailure {
    Spawn(String),
    TimedOut,
}

pub(super) async fn run_process(
    program: &Path,
    args: &[String],
    cwd: Option<&Path>,
    envs: &[(String, String)],
    timeout: Duration,
) -> Result<ProcessOutput, ProcessFailure> {
    run_process_with_stdin(program, args, cwd, envs, None, timeout).await
}

pub(super) async fn run_process_with_stdin(
    program: &Path,
    args: &[String],
    cwd: Option<&Path>,
    envs: &[(String, String)],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<ProcessOutput, ProcessFailure> {
    let mut command = tokio::process::Command::new(program);
    paseo_core::bounded_command::configure_background_command(command.as_std_mut());
    command
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    if !envs.is_empty() {
        command.envs(
            envs.iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        );
    }
    let mut child = command
        .spawn()
        .map_err(|error| ProcessFailure::Spawn(error.to_string()))?;
    let writer = match (stdin, child.stdin.take()) {
        (Some(input), Some(mut pipe)) => {
            let input = input.to_vec();
            Some(tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = pipe.write_all(&input).await;
                drop(pipe);
            }))
        }
        _ => None,
    };
    let result = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => Ok(ProcessOutput {
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }),
        Ok(Err(error)) => Err(ProcessFailure::Spawn(error.to_string())),
        Err(_) => Err(ProcessFailure::TimedOut),
    };
    if let Some(writer) = writer {
        writer.abort();
    }
    result
}

struct GitOutput {
    exit_code: i32,
    stdout: String,
}

async fn run_git(
    args: &[String],
    cwd: &Path,
    env_overlay: &[(String, String)],
    accept_exit_codes: &[i32],
    timeout: Duration,
) -> Result<GitOutput, String> {
    let mut command_args = vec![
        "-c".to_owned(),
        "core.quotepath=false".to_owned(),
        "-c".to_owned(),
        "core.fsmonitor=false".to_owned(),
    ];
    command_args.extend(args.iter().cloned());
    let mut envs = BTreeMap::new();
    envs.insert(GIT_ENV_KEY.to_owned(), "0".to_owned());
    for (key, value) in env_overlay {
        envs.insert(key.clone(), value.clone());
    }
    let envs: Vec<(String, String)> = envs.into_iter().collect();
    let command = args.join(" ");
    let output = run_process(Path::new("git"), &command_args, Some(cwd), &envs, timeout)
        .await
        .map_err(|failure| match failure {
            ProcessFailure::Spawn(error) => format!("Git command failed: git {command}: {error}"),
            ProcessFailure::TimedOut => format!(
                "Git command timed out after {}ms: git {command}",
                timeout.as_millis()
            ),
        })?;
    if let Some(exit_code) = output.exit_code
        && accept_exit_codes.contains(&exit_code)
    {
        return Ok(GitOutput {
            exit_code,
            stdout: output.stdout,
        });
    }
    let stderr = output.stderr.trim();
    let stderr = if stderr.is_empty() {
        "(no stderr)"
    } else {
        stderr
    };
    Err(format!(
        "Git command failed: git {command} (exit code: {}, signal: none)\n{stderr}",
        output
            .exit_code
            .map_or_else(|| "null".to_owned(), |code| code.to_string())
    ))
}

const BUILD_OUTPUT_LIMIT: usize = 64 * 1024;

fn build_output_tail(bytes: &[u8]) -> String {
    let start = bytes.len().saturating_sub(BUILD_OUTPUT_LIMIT);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

fn format_build_command(command: &[String]) -> String {
    command
        .iter()
        .map(|argument| {
            serde_json::to_string(argument).expect("serializing a JSON string cannot fail")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_build_output(stdout: &str, stderr: &str) -> String {
    let output = [stdout, stderr]
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let output = output.trim();
    if output.is_empty() {
        String::new()
    } else {
        format!("\n{output}")
    }
}

async fn remove_tree(path: &Path) -> Result<(), String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("failed to remove {}: {error}", path.display())),
    })
    .await
    .map_err(|error| format!("plugin cleanup task failed: {error}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeMap;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use serde_json::json;
    use tempfile::tempdir;

    use super::npm::acquire_npm;

    fn run_git_sync(repo: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-c")
            .arg("user.name=Paseo Tests")
            .arg("-c")
            .arg("user.email=paseo@example.test")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("git should run");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn write_plugin(directory: &Path, id: &str) {
        fs::create_dir_all(directory).unwrap();
        fs::write(
            directory.join("paseo-plugin.json"),
            serde_json::to_string(&json!({
                "id": id,
                "requirements": {"paseo": ">=0.8.0"},
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            directory.join("index.server.ts"),
            "export default function contribute() { return () => {}; }\n",
        )
        .unwrap();
    }

    fn commit_all(repo: &Path, message: &str) -> String {
        run_git_sync(repo, &["add", "-A"]);
        run_git_sync(repo, &["commit", "-qm", message]);
        run_git_sync(repo, &["rev-parse", "HEAD"])
    }

    fn create_git_repository(repo: &Path) -> String {
        fs::create_dir_all(repo).unwrap();
        run_git_sync(repo, &["init", "-q", "-b", "main"]);
        write_plugin(repo, "managed-example");
        commit_all(repo, "initial")
    }

    fn file_url(path: &Path) -> String {
        format!("file://{}", path.to_string_lossy())
    }

    #[test]
    fn registry_reference_matches_protocol_expectations() {
        assert_eq!(
            parse_registry_reference("omercnet/dracula", None),
            Some(PluginRegistryIdentity {
                url: "https://plugins.paseo.sh".into(),
                id: "omercnet/dracula".into(),
            })
        );
        assert_eq!(
            parse_registry_reference("acme/plugin", Some("https://internal.example/registry/")),
            Some(PluginRegistryIdentity {
                url: "https://internal.example/registry".into(),
                id: "acme/plugin".into(),
            })
        );
        assert_eq!(
            parse_registry_reference("internal.example:8443/acme/plugin", None),
            Some(PluginRegistryIdentity {
                url: "https://internal.example:8443".into(),
                id: "acme/plugin".into(),
            })
        );
        assert_eq!(parse_registry_reference("github:acme/plugin", None), None);
        assert_eq!(parse_registry_reference("npm:@acme/plugin", None), None);
    }

    #[test]
    fn default_registry_url_is_resolved_once_for_browsing_and_install() {
        let resolved = super::registry::resolve_default_registry_url(
            None,
            Some("https://registry.internal/base/"),
        );
        assert_eq!(resolved, "https://registry.internal/base");
        assert_eq!(
            parse_registry_reference("acme/example", Some(&resolved)),
            Some(PluginRegistryIdentity {
                url: resolved,
                id: "acme/example".into(),
            })
        );
        assert_eq!(
            super::registry::resolve_default_registry_url(
                Some("https://configured.internal/"),
                Some("https://env.internal/"),
            ),
            "https://configured.internal"
        );
        assert_eq!(
            super::registry::resolve_default_registry_url(None, None),
            "https://plugins.paseo.sh"
        );
        let home = tempdir().unwrap();
        let sources = ManagedPluginSources::load(
            home.path(),
            ManagedSourceOptions {
                npm: None,
                registry: RegistryOptions {
                    default_url: Some("https://configured.internal/".into()),
                    registries: BTreeMap::new(),
                },
            },
        )
        .unwrap();
        assert_eq!(
            sources.options.registry.default_url.as_deref(),
            Some("https://configured.internal")
        );
    }

    #[test]
    fn git_sources_normalize_and_redact_credentials() {
        assert_eq!(
            normalize_git_source("github:fixture/repository").unwrap(),
            "https://github.com/fixture/repository.git"
        );
        assert_eq!(
            normalize_git_source("github:fixture/repository.git").unwrap(),
            "https://github.com/fixture/repository.git"
        );
        assert_eq!(
            normalize_git_source("git:fixture/repository").unwrap(),
            "https://github.com/fixture/repository.git"
        );
        assert_eq!(
            normalize_git_source("git:https://example.test/plugin.git").unwrap(),
            "https://example.test/plugin.git"
        );
        assert_eq!(
            normalize_git_source("https://github.com/fixture/repository.git").unwrap(),
            "https://github.com/fixture/repository.git"
        );
        assert_eq!(
            normalize_git_source("git:git@example.test:owner/repository.git").unwrap(),
            "git@example.test:owner/repository.git"
        );
        assert_eq!(
            normalize_git_source("github:bad").unwrap_err(),
            "Use github:owner/repository for a GitHub plugin source"
        );
        assert!(
            normalize_git_source("not-a-source")
                .unwrap_err()
                .contains("Plugin source is neither an existing directory nor a Git URL")
        );

        let remote = "http://oauth2:super-secret@127.0.0.1:1234/missing.git";
        assert_eq!(
            redact_remote_credentials(remote),
            "http://127.0.0.1:1234/missing.git"
        );
        assert_eq!(redact_remote_credentials("file:///repo"), "file:///repo");
        let redacted = redact_remote_error(
            format!("clone rejected for oauth2:super-secret at {remote}\n"),
            remote,
        );
        assert!(redacted.contains("clone rejected for [redacted]:[redacted]"));
        assert!(!redacted.contains("oauth2"));
        assert!(!redacted.contains("super-secret"));
        assert!(!redacted.contains(remote));
    }

    #[test]
    fn plugin_paths_and_npm_sources_validate() {
        assert_eq!(normalize_plugin_path(None).unwrap(), ".");
        assert_eq!(normalize_plugin_path(Some(".")).unwrap(), ".");
        assert_eq!(normalize_plugin_path(Some("nested")).unwrap(), "nested");
        assert_eq!(normalize_plugin_path(Some("a/./b//c")).unwrap(), "a/b/c");
        assert_eq!(normalize_plugin_path(Some("a/../b")).unwrap(), "b");
        assert_eq!(
            normalize_plugin_path(Some("/absolute")).unwrap_err(),
            "Plugin path must be relative to the repository"
        );
        assert_eq!(
            normalize_plugin_path(Some("../outside")).unwrap_err(),
            "Plugin path must stay inside the repository"
        );
        assert!(npm::is_npm_source("npm:review"));
        assert!(npm::is_npm_source("review"));
        assert!(npm::is_npm_source("review@1.2.0"));
        assert!(npm::is_npm_source("@team/review@next"));
        assert!(!npm::is_npm_source("Review"));
        assert!(!npm::is_npm_source("owner/review"));
    }

    fn fake_npm_script(directory: &Path) -> PathBuf {
        let script = directory.join("fake-npm");
        let content = r#"#!/bin/sh
set -eu
if [ "$1" = "install" ]; then
  version=1.2.3
  integrity=sha512-demo
  if grep -q '1\.3\.0' package.json; then
    version=1.3.0
    integrity=sha512-demo2
  fi
  mkdir -p node_modules/demo-plugin
  printf '{"name":"demo-plugin","version":"%s"}\n' "$version" > node_modules/demo-plugin/package.json
  printf '{"id":"demo-plugin","requirements":{"paseo":">=0.8.0"}}\n' > node_modules/demo-plugin/paseo-plugin.json
  printf '{"lockfileVersion":3,"packages":{"node_modules/demo-plugin":{"version":"%s","resolved":"https://registry.example/demo-plugin-%s.tgz","integrity":"%s"}}}\n' "$version" "$version" "$integrity" > package-lock.json
  exit 0
fi
if [ "$1" = "view" ]; then
  case "$2" in
    *@1.2.3)
      printf '%s' '{"version":"1.2.3","dist":{"tarball":"https://registry.example/demo-plugin-1.2.3.tgz","integrity":"sha512-demo"}}'
      ;;
    *@latest)
      printf '%s' '[{"version":"1.2.3","dist":{"tarball":"https://registry.example/demo-plugin-1.2.3.tgz","integrity":"sha512-demo"}},{"version":"1.3.0","dist":{"tarball":"https://registry.example/demo-plugin-1.3.0.tgz","integrity":"sha512-demo2"}}]'
      ;;
    *)
      exit 1
      ;;
  esac
  exit 0
fi
exit 1
"#;
        fs::write(&script, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        script
    }

    #[tokio::test]
    async fn npm_source_installs_tracks_revision_and_previews_updates() {
        let home = tempdir().unwrap();
        let bin = tempdir().unwrap();
        let npm = fake_npm_script(bin.path());
        let options = ManagedSourceOptions {
            npm: Some(npm.clone()),
            registry: RegistryOptions::default(),
        };
        let sources = ManagedPluginSources::load(home.path(), options).unwrap();

        let candidate = sources
            .prepare_install(
                InstallInput {
                    source: "npm:demo-plugin@^1.0.0".into(),
                    r#ref: None,
                    plugin_path: None,
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(candidate.default_id, "demo-plugin");
        assert_eq!(
            candidate.record,
            ManagedPluginRecord::Npm { registry: None }
        );
        assert!(candidate.directory.ends_with("node_modules/demo-plugin"));

        let placed = sources.place("managed-example", &candidate).await.unwrap();
        sources
            .verify_candidate("managed-example", &placed, None)
            .await
            .unwrap();
        sources
            .commit("managed-example", placed.record.clone())
            .unwrap();

        let configured = placed.directory.to_string_lossy().into_owned();
        let described = sources
            .describe("managed-example", &configured)
            .await
            .unwrap();
        assert_eq!(
            described.identity,
            PluginSourceIdentity::Npm {
                package_name: "demo-plugin".into(),
                plugin_path: ".".into(),
                registry: None,
            }
        );
        assert_eq!(described.current_revision.as_deref(), Some("1.2.3"));
        let saved: Value = serde_json::from_str(
            &fs::read_to_string(home.path().join("plugins/sources.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["managed-example"], json!({"kind": "npm"}));

        let preview = sources
            .preview("managed-example", &configured, None)
            .await
            .unwrap();
        assert_eq!(preview.outcome, PluginUpdatePreviewOutcome::Update);
        assert_eq!(
            preview.target,
            Some(PluginUpdateTarget::Npm {
                version: "1.3.0".into(),
                resolved: "https://registry.example/demo-plugin-1.3.0.tgz".into(),
                integrity: "sha512-demo2".into(),
            })
        );
        let proposal = preview.proposal.clone().expect("update proposal");
        assert!(preview.links.is_empty());
        assert_eq!(proposal.expected.revision, "1.2.3");

        let prepared = sources
            .prepare_update(&proposal, &configured)
            .await
            .unwrap();
        let updated = sources.place("managed-example", &prepared).await.unwrap();
        sources
            .verify_candidate("managed-example", &updated, Some(&proposal.target))
            .await
            .unwrap();
        sources
            .commit("managed-example", updated.record.clone())
            .unwrap();
        let updated_path = updated.directory.to_string_lossy().into_owned();
        let described = sources
            .describe("managed-example", &updated_path)
            .await
            .unwrap();
        assert_eq!(described.current_revision.as_deref(), Some("1.3.0"));
        let stale = sources.assert_current(&proposal, &updated_path).await;
        assert!(stale.unwrap_err().contains("changed since review"));

        let current = sources
            .preview("managed-example", &updated_path, None)
            .await
            .unwrap();
        assert_eq!(current.outcome, PluginUpdatePreviewOutcome::Current);
        let downgrade = sources
            .preview(
                "managed-example",
                &updated_path,
                Some(&PluginUpdateSelection::Npm {
                    version: "1.2.3".into(),
                }),
            )
            .await
            .unwrap();
        assert_eq!(downgrade.outcome, PluginUpdatePreviewOutcome::Update);

        sources
            .remove_version("managed-example", &configured)
            .await
            .unwrap();
        assert!(!placed.version_root.exists());
        sources.remove("managed-example").await.unwrap();
        assert!(!home.path().join("plugins/managed-example").exists());
        let saved: Value = serde_json::from_str(
            &fs::read_to_string(home.path().join("plugins/sources.json")).unwrap(),
        )
        .unwrap();
        assert!(saved.get("managed-example").is_none());
    }

    #[tokio::test]
    async fn npm_source_errors_before_network_or_missing_tool() {
        let home = tempdir().unwrap();
        let staging = tempdir().unwrap();
        let missing_npm = home.path().join("missing-npm");
        let sources = ManagedPluginSources::load(
            home.path(),
            ManagedSourceOptions {
                npm: Some(missing_npm),
                registry: RegistryOptions::default(),
            },
        )
        .unwrap();
        let error = sources
            .prepare_install(
                InstallInput {
                    source: "npm:demo-plugin@1.0.0".into(),
                    r#ref: Some("main".into()),
                    plugin_path: None,
                },
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error,
            "Plugin --ref is only valid for Git sources; use npm:package@version for npm"
        );
        let error = sources
            .prepare_install(
                InstallInput {
                    source: "npm:demo-plugin@1.0.0".into(),
                    r#ref: None,
                    plugin_path: None,
                },
                None,
            )
            .await
            .unwrap_err();
        assert!(error.contains("npm is required on the daemon host"));
        let error = acquire_npm("npm:INVALID", staging.path(), None, None)
            .await
            .unwrap_err();
        assert!(error.starts_with("Invalid npm plugin source: npm:INVALID."));
    }

    #[tokio::test]
    async fn git_source_installs_tracks_revision_and_updates() {
        let home = tempdir().unwrap();
        let repo_root = tempdir().unwrap();
        let repo = repo_root.path().join("repo");
        let initial = create_git_repository(&repo);
        let remote = file_url(&repo);
        let sources =
            ManagedPluginSources::load(home.path(), ManagedSourceOptions::default()).unwrap();

        let candidate = sources
            .prepare_install(
                InstallInput {
                    source: format!("git:{remote}"),
                    r#ref: None,
                    plugin_path: None,
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(candidate.default_id, "managed-example");
        assert_eq!(
            candidate.record,
            ManagedPluginRecord::Git {
                remote: remote.clone(),
                registry: None,
            }
        );
        let placed = sources.place("managed-example", &candidate).await.unwrap();
        assert!(
            placed
                .directory
                .starts_with(home.path().join("plugins/managed-example"))
        );
        sources
            .verify_candidate("managed-example", &placed, None)
            .await
            .unwrap();
        sources
            .commit("managed-example", placed.record.clone())
            .unwrap();

        let configured = placed.directory.to_string_lossy().into_owned();
        let described = sources
            .describe("managed-example", &configured)
            .await
            .unwrap();
        assert_eq!(
            described.identity,
            PluginSourceIdentity::Git {
                remote: remote.clone(),
                plugin_path: ".".into(),
                registry: None,
            }
        );
        assert_eq!(
            described.current_revision.as_deref(),
            Some(initial.as_str())
        );
        let saved: Value = serde_json::from_str(
            &fs::read_to_string(home.path().join("plugins/sources.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            saved["managed-example"],
            json!({"kind": "git", "remote": remote})
        );

        fs::write(repo.join("revision.txt"), "v2").unwrap();
        let updated_commit = commit_all(&repo, "update");
        let preview = sources
            .preview("managed-example", &configured, None)
            .await
            .unwrap();
        assert_eq!(preview.outcome, PluginUpdatePreviewOutcome::Update);
        assert_eq!(
            preview.target,
            Some(PluginUpdateTarget::Git {
                commit: updated_commit.clone(),
            })
        );
        let proposal = preview.proposal.clone().expect("update proposal");
        sources
            .assert_current(&proposal, &configured)
            .await
            .unwrap();
        let prepared = sources
            .prepare_update(&proposal, &configured)
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(prepared.directory.join("revision.txt")).unwrap(),
            "v2"
        );
        let updated = sources.place("managed-example", &prepared).await.unwrap();
        sources
            .verify_candidate("managed-example", &updated, Some(&proposal.target))
            .await
            .unwrap();
        let updated_path = updated.directory.to_string_lossy().into_owned();
        let described = sources
            .describe("managed-example", &updated_path)
            .await
            .unwrap();
        assert_eq!(
            described.current_revision.as_deref(),
            Some(updated_commit.as_str())
        );
        assert!(
            sources
                .assert_current(&proposal, &updated_path)
                .await
                .unwrap_err()
                .contains("changed since review")
        );
        sources
            .commit("managed-example", updated.record.clone())
            .unwrap();
        sources
            .remove_version("managed-example", &configured)
            .await
            .unwrap();
        assert!(!placed.version_root.exists());
        sources.remove("managed-example").await.unwrap();
        assert!(!home.path().join("plugins/managed-example").exists());

        fs::write(repo.join("revision.txt"), "v3").unwrap();
        let _ = commit_all(&repo, "third");
        let tagged = sources
            .prepare_install(
                InstallInput {
                    source: remote.clone(),
                    r#ref: Some("HEAD".into()),
                    plugin_path: None,
                },
                None,
            )
            .await
            .unwrap();
        let tagged = sources.place("tagged-example", &tagged).await.unwrap();
        sources
            .commit("tagged-example", tagged.record.clone())
            .unwrap();
        let configured = tagged.directory.to_string_lossy().into_owned();
        let tagged_preview = sources
            .preview("tagged-example", &configured, None)
            .await
            .unwrap();
        assert_eq!(tagged_preview.outcome, PluginUpdatePreviewOutcome::Current);
        sources.remove("tagged-example").await.unwrap();
    }

    struct RecordedRequest {
        path: String,
        headers: BTreeMap<String, String>,
    }

    struct FixtureServer {
        address: String,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl FixtureServer {
        fn start(document: impl Fn(&str) -> (u16, String) + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let requests_for_thread = Arc::clone(&requests);
            let stop_for_thread = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !stop_for_thread.load(AtomicOrdering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut buffer = Vec::new();
                            let mut chunk = [0_u8; 4096];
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
                            let text = String::from_utf8_lossy(&buffer);
                            let mut lines = text.split("\r\n");
                            let request_line = lines.next().unwrap_or("");
                            let path = request_line
                                .split_whitespace()
                                .nth(1)
                                .unwrap_or("/")
                                .to_owned();
                            let mut headers = BTreeMap::new();
                            for line in lines {
                                if line.is_empty() {
                                    break;
                                }
                                if let Some((name, value)) = line.split_once(':') {
                                    headers.insert(
                                        name.trim().to_ascii_lowercase(),
                                        value.trim().to_owned(),
                                    );
                                }
                            }
                            requests_for_thread.lock().unwrap().push(RecordedRequest {
                                path: path.clone(),
                                headers,
                            });
                            let (status, body) = document(&path);
                            let response = format!(
                                "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                if status == 200 { "OK" } else { "Error" },
                                body.len()
                            );
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                address,
                requests,
                stop,
                handle: Some(handle),
            }
        }

        fn url(&self) -> String {
            format!("http://{}", self.address)
        }
    }

    impl Drop for FixtureServer {
        fn drop(&mut self) {
            self.stop.store(true, AtomicOrdering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[tokio::test]
    async fn registry_installs_pinned_git_artifact_and_polls_without_install_intent() {
        let home = tempdir().unwrap();
        let repo_root = tempdir().unwrap();
        let repo = repo_root.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        run_git_sync(&repo, &["init", "-q", "-b", "main"]);
        write_plugin(&repo.join("packages/example"), "managed-example");
        let commit = commit_all(&repo, "plugin in monorepo");
        let remote = file_url(&repo);
        let document = json!({
            "id": "acme/example",
            "artifact": {
                "kind": "git",
                "remote": remote,
                "commit": commit,
                "pluginPath": "packages/example",
            },
        })
        .to_string();
        let server = FixtureServer::start(move |path| {
            if path == "/plugins/acme/example.json" {
                (200, document.clone())
            } else {
                (404, String::new())
            }
        });
        let base = server.url();
        let host = server.address.clone();
        let sources = ManagedPluginSources::load(
            home.path(),
            ManagedSourceOptions {
                npm: None,
                registry: RegistryOptions {
                    default_url: Some(base.clone()),
                    registries: BTreeMap::from([(host, "Bearer test".to_owned())]),
                },
            },
        )
        .unwrap();

        let error = sources
            .prepare_install(
                InstallInput {
                    source: "acme/example".into(),
                    r#ref: Some("main".into()),
                    plugin_path: None,
                },
                None,
            )
            .await
            .unwrap_err();
        assert!(error.contains("Registry installs pin the reviewed revision"));
        assert!(server.requests.lock().unwrap().is_empty());

        let candidate = sources
            .prepare_install(
                InstallInput {
                    source: "acme/example".into(),
                    r#ref: None,
                    plugin_path: None,
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(candidate.default_id, "managed-example");
        assert_eq!(
            candidate.record,
            ManagedPluginRecord::Git {
                remote: remote.clone(),
                registry: Some(PluginRegistryIdentity {
                    url: base.clone(),
                    id: "acme/example".into(),
                }),
            }
        );
        let placed = sources.place("managed-example", &candidate).await.unwrap();
        sources
            .verify_candidate("managed-example", &placed, None)
            .await
            .unwrap();
        sources
            .commit("managed-example", placed.record.clone())
            .unwrap();
        let configured = placed.directory.to_string_lossy().into_owned();
        let described = sources
            .describe("managed-example", &configured)
            .await
            .unwrap();
        assert_eq!(
            described.identity,
            PluginSourceIdentity::Git {
                remote: remote.clone(),
                plugin_path: "packages/example".into(),
                registry: Some(PluginRegistryIdentity {
                    url: base.clone(),
                    id: "acme/example".into(),
                }),
            }
        );
        assert_eq!(described.current_revision.as_deref(), Some(commit.as_str()));

        let preview = sources
            .preview("managed-example", &configured, None)
            .await
            .unwrap();
        assert_eq!(preview.outcome, PluginUpdatePreviewOutcome::Current);
        assert!(preview.proposal.is_none());

        {
            let requests = server.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0].path, "/plugins/acme/example.json");
            assert_eq!(
                requests[0].headers.get("authorization").map(String::as_str),
                Some("Bearer test")
            );
            assert_eq!(
                requests[0]
                    .headers
                    .get("x-paseo-install")
                    .map(String::as_str),
                Some("1")
            );
            assert_eq!(requests[1].path, "/plugins/acme/example.json");
            assert_eq!(
                requests[1].headers.get("authorization").map(String::as_str),
                Some("Bearer test")
            );
            assert!(!requests[1].headers.contains_key("x-paseo-install"));
        }

        let missing = sources
            .prepare_install(
                InstallInput {
                    source: "acme/missing".into(),
                    r#ref: None,
                    plugin_path: None,
                },
                None,
            )
            .await
            .unwrap_err();
        assert!(missing.contains("Plugin acme/missing was not found in registry"));
        assert!(missing.contains("If you intended a local directory, use ./acme/missing."));
        assert!(missing.contains("If you intended a GitHub source, use git:acme/missing"));
    }

    #[tokio::test]
    async fn registry_browses_directory_and_rejects_unsafe_credentials() {
        let home = tempdir().unwrap();
        let listing = json!({
            "id": "acme/example",
            "name": "Example",
            "description": "Test",
            "requirements": {"paseo": ">=0.18.2", "app": ">=0.12.0"},
            "categories": ["tools"],
            "author": {"github": "acme"},
            "repository": {"url": "https://github.com/acme/example"},
            "artifact": {
                "kind": "git",
                "remote": "https://github.com/acme/example.git",
                "commit": "a".repeat(40),
                "tag": "v1.0.0",
            },
            "media": [],
            "submittedAt": "2026-10-03",
            "reviewedAt": "2026-10-03",
            "updatedAt": "2026-10-03",
            "publishedAt": "2026-10-03",
        });
        let index = json!({
            "schemaVersion": 1,
            "registry": {"name": "Internal", "url": "http://registry.test"},
            "categories": [{"slug": "tools", "label": "Tools"}],
            "plugins": [
                listing.clone(),
                {"id": "acme/future", "name": "Future", "description": "Future",
                 "categories": [], "author": {"github": "acme"},
                 "repository": {"url": "https://github.com/acme/future"},
                 "artifact": {"kind": "oci"},
                 "media": [],
                 "submittedAt": "2026-10-03", "reviewedAt": "2026-10-03",
                 "updatedAt": "2026-10-03", "publishedAt": "2026-10-03"}
            ],
            "featured": ["acme/example"],
            "generatedAt": "2026-10-03",
        });
        let mut detail = listing.clone();
        detail["readme"] = json!("# Example");
        let mut other = listing.clone();
        other["readme"] = json!("# Other");
        let server = FixtureServer::start(move |path| match path {
            "/internal/index.json" => (200, index.to_string()),
            "/internal/plugins/acme/example.json" => (200, detail.to_string()),
            "/internal/plugins/acme/other.json" => (200, other.to_string()),
            _ => (404, String::new()),
        });
        let host = server.address.clone();
        let options = ManagedSourceOptions {
            npm: None,
            registry: RegistryOptions {
                default_url: Some(format!("{}/internal/", server.url())),
                registries: BTreeMap::from([(host.clone(), "Bearer test".to_owned())]),
            },
        };
        let sources = ManagedPluginSources::load(home.path(), options).unwrap();
        let browsed = sources.list_registry().await.unwrap();
        assert_eq!(browsed.plugins.len(), 1);
        assert_eq!(browsed.plugins[0].id, "acme/example");
        assert_eq!(
            browsed.plugins[0].extra.get("requirements"),
            Some(&json!({"paseo": ">=0.18.2", "app": ">=0.12.0"}))
        );
        assert_eq!(browsed.featured, vec!["acme/example"]);
        let detail = sources.get_registry_plugin("acme/example").await.unwrap();
        assert_eq!(detail.readme, "# Example");
        assert_eq!(
            sources.get_registry_plugin("acme/other").await.unwrap_err(),
            "Registry returned a different plugin ID"
        );
        assert!(
            sources
                .get_registry_plugin("acme/missing")
                .await
                .unwrap_err()
                .contains("Plugin registry returned 404 for plugins/acme/missing.json")
        );
        assert!(sources.get_registry_plugin("../index").await.is_err());
        {
            let requests = server.requests.lock().unwrap();
            assert_eq!(requests.len(), 4);
            assert!(requests.iter().all(|request| {
                request.headers.get("authorization").map(String::as_str) == Some("Bearer test")
            }));
            assert!(
                requests
                    .iter()
                    .all(|request| !request.headers.contains_key("x-paseo-install"))
            );
        }

        let insecure = ManagedPluginSources::load(
            home.path(),
            ManagedSourceOptions {
                npm: None,
                registry: RegistryOptions {
                    default_url: Some("http://registry.example".into()),
                    registries: BTreeMap::from([("registry.example".into(), "Bearer test".into())]),
                },
            },
        )
        .unwrap();
        assert_eq!(
            insecure.list_registry().await.unwrap_err(),
            "Registry credentials require HTTPS"
        );
        assert_eq!(
            insecure
                .get_registry_plugin("acme/example")
                .await
                .unwrap_err(),
            "Registry credentials require HTTPS"
        );
    }

    #[tokio::test]
    async fn registry_pin_outcomes_match_upstream_and_reject_explicit_targets() {
        let home = tempdir().unwrap();
        let repo_root = tempdir().unwrap();
        let repo = repo_root.path().join("repo");
        let first = create_git_repository(&repo);
        fs::write(repo.join("revision.txt"), "second").unwrap();
        let second = commit_all(&repo, "second");
        let remote = file_url(&repo);
        let pinned = Arc::new(Mutex::new(first.clone()));
        let pinned_for_server = Arc::clone(&pinned);
        let server = FixtureServer::start(move |path| {
            if path == "/plugins/acme/example.json" {
                let commit = pinned_for_server.lock().unwrap().clone();
                (
                    200,
                    json!({
                        "id": "acme/example",
                        "artifact": {
                            "kind": "git",
                            "remote": remote,
                            "commit": commit,
                        },
                    })
                    .to_string(),
                )
            } else {
                (404, String::new())
            }
        });
        let sources = ManagedPluginSources::load(
            home.path(),
            ManagedSourceOptions {
                npm: None,
                registry: RegistryOptions {
                    default_url: Some(server.url()),
                    registries: BTreeMap::new(),
                },
            },
        )
        .unwrap();
        // Installed at the older pin: a forward registry repin is an update.
        let candidate = sources
            .prepare_install(
                InstallInput {
                    source: "acme/example".into(),
                    r#ref: None,
                    plugin_path: None,
                },
                None,
            )
            .await
            .unwrap();
        let placed = sources.place("managed-example", &candidate).await.unwrap();
        sources
            .commit("managed-example", placed.record.clone())
            .unwrap();
        let configured = placed.directory.to_string_lossy().into_owned();
        *pinned.lock().unwrap() = second.clone();
        let forward = sources
            .preview("managed-example", &configured, None)
            .await
            .unwrap();
        assert_eq!(forward.outcome, PluginUpdatePreviewOutcome::Update);
        assert_eq!(
            forward.target,
            Some(PluginUpdateTarget::Git {
                commit: second.clone(),
            })
        );
        assert!(forward.proposal.is_some());

        // Installed at the newer commit: an older registry pin without an explicit target is
        // installed-newer, matching upstream gitUpdateOutcome's default behavior.
        sources.remove("managed-example").await.unwrap();
        let candidate = sources
            .prepare_install(
                InstallInput {
                    source: "acme/example".into(),
                    r#ref: None,
                    plugin_path: None,
                },
                None,
            )
            .await
            .unwrap();
        let placed = sources.place("managed-example", &candidate).await.unwrap();
        sources
            .commit("managed-example", placed.record.clone())
            .unwrap();
        let configured = placed.directory.to_string_lossy().into_owned();
        *pinned.lock().unwrap() = first.clone();
        let older = sources
            .preview("managed-example", &configured, None)
            .await
            .unwrap();
        assert_eq!(older.outcome, PluginUpdatePreviewOutcome::InstalledNewer);
        assert_eq!(
            older.target,
            Some(PluginUpdateTarget::Git {
                commit: first.clone(),
            })
        );
        assert!(older.proposal.is_none());

        // Registry updates only accept the reviewed registry pin; explicit targets are rejected.
        let error = sources
            .preview(
                "managed-example",
                &configured,
                Some(&PluginUpdateSelection::Git {
                    r#ref: first.clone(),
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(error, "Registry updates use only the reviewed registry pin");
    }
}
