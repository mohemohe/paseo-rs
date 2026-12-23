//! Worktree-backed workspace provisioning: upstream
//! `createPaseoWorktree` (packages/server/src/server/paseo-worktree-service.ts:79) and
//! `createWorktreeCore` (packages/server/src/server/worktree-core.ts:95).
//!
//! The worktree itself is created by `paseo_core::workspace_provisioning::create_paseo_worktree`
//! at `<worktrees.root>/<project hash>/<slug>` (default root `$PASEO_HOME/worktrees`), then registered as a
//! Paseo-owned `worktree` workspace.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use crate::services::plugin::{self, caller, lifecycle};
use paseo_core::get_pid_lock_info;
use paseo_core::paths::{are_equivalent_paths, last_path_segment, normalize_path_for_identity};
use paseo_core::registry::UntrustedWorkspaceSource;
use paseo_core::registry::{
    ProjectAllocationInput, ProjectKind, ProjectRecord, ProjectRegistry, WorkspaceKind,
    WorkspaceRecord, WorkspaceRegistry, apply_metadata_patch, create_workspace_record,
    get_or_create_active_project,
};
use paseo_core::workspace_provisioning::{
    self as provisioning, ChangeRequestCheckoutTarget, CheckoutRef, CreatedWorktree,
    WorktreeStageOptions,
};
use paseo_core::workspace_provisioning::{
    GitClient, SystemProcessRunner, WorktreeSource, create_paseo_worktree_from_source,
    expand_tilde, has_paseo_worktree_metadata, is_paseo_owned_worktree_path, slugify,
    validate_branch_slug,
};
use paseo_protocol::{EntityMetadata, WorktreeAction};
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use super::{GitRuntimeService, derive_project_key_for_checkout};
use crate::router::iso8601_utc_now;

/// Upstream `WorktreeWireErrorCode` (packages/server/src/server/worktree-errors.ts:4).
const UNKNOWN_CODE: &str = "unknown";
const UNKNOWN_BRANCH_CODE: &str = "unknown_branch";
const MISSING_CHECKOUT_TARGET_CODE: &str = "missing_checkout_target";
/// Upstream `SessionRequestError("source_required")` (session.ts:8206).
const SOURCE_REQUIRED_CODE: &str = "source_required";
const PROJECT_NOT_FOUND_CODE: &str = "project_not_found";

/// Upstream `conventional` default-branch candidates (utils/worktree-base-ref.ts:5).
const CONVENTIONAL_BRANCHES: [&str; 4] = ["main", "master", "trunk", "develop"];

/// One request to create a worktree-backed workspace, from either a `workspace.create.request`
/// worktree source or an agent-create `worktree` target.
pub(crate) struct WorktreeRequest {
    pub cwd: Option<String>,
    pub project_id: Option<String>,
    pub worktree_slug: Option<String>,
    pub action: Option<WorktreeAction>,
    pub ref_name: Option<String>,
    pub base_branch: Option<String>,
    pub branch_name: Option<String>,
    /// The request names a change request (`checkoutSource` / `githubPrNumber`).
    pub change_request: Option<ChangeRequest>,
    pub workspace_id: String,
    pub title: Option<String>,
    pub metadata: Option<EntityMetadata>,
    pub background: bool,
    pub parent_workspace_id: Option<String>,
}

#[derive(Debug)]
pub(crate) struct WorktreeError {
    pub message: String,
    pub code: &'static str,
}

impl WorktreeError {
    fn new(message: impl Into<String>, code: &'static str) -> Self {
        Self {
            message: message.into(),
            code,
        }
    }

    fn unknown(message: impl Into<String>) -> Self {
        Self::new(message, UNKNOWN_CODE)
    }
}

/// A created worktree and the workspace registered for it.
#[derive(Clone, Debug)]
pub(crate) struct ProvisionedWorktree {
    pub workspace: WorkspaceRecord,
    pub project: ProjectRecord,
    paseo_home: PathBuf,
    repo_cwd: PathBuf,
    worktree_root: PathBuf,
}

pub(crate) struct ChangeRequest {
    git: GitRuntimeService,
    forge: Option<String>,
    number: u64,
    resolved: Option<Result<Box<ChangeRequestCheckoutTarget>, String>>,
}

impl ChangeRequest {
    pub(crate) fn from_source(
        git: &GitRuntimeService,
        source: Option<&paseo_protocol::ChangeRequestCheckoutSource>,
        legacy: Option<u64>,
    ) -> Option<Self> {
        Some(Self {
            resolved: None,
            git: git.clone(),
            forge: source.and_then(|source| source.forge.clone()),
            number: source.map(|source| source.number).or(legacy)?,
        })
    }
}

fn resolve_repo(
    git: &GitClient<SystemProcessRunner>,
    source_cwd: &Path,
    paseo_home: &Path,
) -> Result<(provisioning::GitCheckout, String, Option<String>), WorktreeError> {
    // Upstream `WorkspaceGitService.resolveRepoRoot` (workspace-git-service.ts:1107).
    let checkout = git
        .checkout(source_cwd)
        .map_err(|_| WorktreeError::unknown("Create worktree requires a git repository"))?;
    let worktrees_root = crate::services::worktrees_root(paseo_home);
    let paseo_owned = is_owned_checkout(&checkout.root_path, paseo_home, worktrees_root.as_deref());
    let repo_root = if paseo_owned {
        checkout
            .main_repo_root
            .clone()
            .unwrap_or_else(|| checkout.root_path.clone())
    } else {
        checkout.root_path.clone()
    };

    Ok((checkout, repo_root, worktrees_root))
}

// Resolve forge metadata on a blocking worker before serializing registry mutations.
// Keep failures on the normal provisioning path so creation receipts capture them.
pub(super) async fn prepare_pr(
    inner: &std::sync::Arc<super::WorkspaceServiceInner>,
    pr: Option<ChangeRequest>,
    cwd: Option<String>,
    project_id: Option<String>,
    reference: Option<String>,
    identity: Option<String>,
) -> Option<ChangeRequest> {
    let mut pr = pr?;
    let inner = inner.clone();
    let git = pr.git.clone();
    let number = pr.number;
    let forge = pr.forge.clone();
    pr.resolved = caller::spawn_blocking(move || {
        if let Some(identity) = identity
            && let Ok(Some(record)) = inner.creations.read(&identity)
            && (record.snapshot.workspace.is_some()
                || record.in_flight.is_some()
                || record.snapshot.outcome_unknown == Some(true))
        {
            return None;
        }
        let client = GitClient {
            runner: SystemProcessRunner,
        };
        let root = resolve_source_cwd(&inner.projects, cwd.as_deref(), project_id.as_deref())
            .and_then(|cwd| resolve_repo(&client, &cwd, &inner.paseo_home))
            .map_err(|e| e.message);
        Some(root.and_then(|(_, root, _)| {
            git.resolve_worktree_pr(
                Path::new(&root),
                forge.as_deref(),
                number,
                reference.as_deref(),
            )
            .map(Box::new)
        }))
    })
    .await
    .unwrap_or_else(|e| Some(Err(e.to_string())));
    Some(pr)
}

pub(crate) fn is_owned_checkout(path: &str, home: &Path, root: Option<&str>) -> bool {
    if is_paseo_owned_worktree_path(path, home, root) {
        return true;
    }
    // A changed worktrees.root does not invalidate a marked, registered linked checkout.
    let cwd = Path::new(path);
    has_paseo_worktree_metadata(cwd)
        && git_stdout(cwd, &["worktree", "list", "--porcelain", "-z"]).is_ok_and(|listing| {
            listing.split("\0\0").skip(1).any(|entry| {
                entry
                    .split('\0')
                    .next()
                    .and_then(|line| line.strip_prefix("worktree "))
                    .is_some_and(|registered| are_equivalent_paths(registered, path))
            })
        })
}

// All provisioning runs on a blocking worker. The requested slug stays locked
// even if a hook redirects the checkout or a manager returns a different path.
struct CheckoutGuard<'a> {
    locks: &'a super::KeyedLocks,
    _target: OwnedMutexGuard<()>,
    checkout: Option<(String, OwnedMutexGuard<()>)>,
}

impl CheckoutGuard<'_> {
    fn follow(&mut self, path: &Path) {
        let key = normalize_path_for_identity(&path.to_string_lossy());
        if self.checkout.as_ref().is_some_and(|(held, _)| held == &key) {
            return;
        }
        // Never wait for a second checkout while holding the first.
        self.checkout = None;
        let guard = self.locks.gate(key.clone()).blocking_lock_owned();
        self.checkout = Some((key, guard));
    }
}

struct PreparedWorktree<'a> {
    _guard: CheckoutGuard<'a>,
    project: SourceProject,
    repo_root: String,
    created: CreatedWorktree,
}

fn rollback_unclaimed(
    workspaces: &WorkspaceRegistry,
    root: &Path,
    error: WorktreeError,
    rollback: impl FnOnce() -> io::Result<()>,
) -> WorktreeError {
    match workspaces.reserve_checkout_removal(root) {
        Ok(Some(_reservation)) => with_rollback(error, rollback()),
        Ok(None) => error,
        Err(failure) => with_rollback(error, Err(failure)),
    }
}

fn rollback_created(
    workspaces: &WorkspaceRegistry,
    home: &Path,
    repo: &str,
    created: &CreatedWorktree,
    error: WorktreeError,
) -> WorktreeError {
    rollback_unclaimed(workspaces, &created.worktree_root, error, || {
        rollback_checkout(
            home,
            Path::new(repo),
            &created.worktree_root,
            created.worktree_manager_plugin_id.as_deref(),
            Some(&created.branch_name),
            created.untrusted_source.is_some(),
        )
    })
}

impl PreparedWorktree<'_> {
    fn ensure_unclaimed(&self, workspaces: &WorkspaceRegistry) -> Result<(), WorktreeError> {
        let root = self.created.worktree_root.to_string_lossy();
        if workspaces
            .list_active()
            .map_err(map_create_error)?
            .iter()
            .any(|record| super::backing::checkout_identity(record) == root)
        {
            return Err(WorktreeError::unknown(format!(
                "Worktree already registered: {root}"
            )));
        }
        Ok(())
    }

    fn register(
        &self,
        home: &Path,
        projects: &ProjectRegistry,
        workspaces: &WorkspaceRegistry,
        request: &WorktreeRequest,
    ) -> Result<ProvisionedWorktree, WorktreeError> {
        if workspaces
            .get(&request.workspace_id)
            .map_err(map_create_error)?
            .is_some()
        {
            return Err(WorktreeError::unknown("workspace_id_conflict"));
        }
        let project = self.project.register(projects)?;
        let workspace = register_worktree_workspace(
            &project,
            workspaces,
            request,
            &self.repo_root,
            &self.created,
        )?;
        lifecycle::emit_workspace(home, "workspace.create.after", &workspace);
        Ok(ProvisionedWorktree {
            workspace,
            project,
            paseo_home: home.to_owned(),
            repo_cwd: PathBuf::from(&self.repo_root),
            worktree_root: self.created.worktree_root.clone(),
        })
    }
}

/// Keep the bootstrap gate only from revalidation through the caller's publication.
/// A failed commit must release it before invoking a manager's rollback callback.
pub(super) fn provision_worktree_workspace(
    inner: &super::WorkspaceServiceInner,
    request: &WorktreeRequest,
    receipt: Option<(&str, &super::CreationRecord)>,
) -> Result<(ProvisionedWorktree, OwnedMutexGuard<()>), WorktreeError> {
    let staged = prepare_worktree_workspace(
        &inner.paseo_home,
        &inner.projects,
        &inner.workspaces,
        &inner.archives.checkouts,
        request,
    )?;
    tokio::runtime::Handle::current().block_on(inner.git.warm(
        &staged.created.workspace_cwd.to_string_lossy(),
        super::runtime::GIT_WARM_BUDGET,
    ));
    let publication = inner.operation_lock.clone().blocking_lock_owned();
    // A directory workspace may have adopted the checkout during the after hook.
    // Check under the publication gate, outside the rollback path.
    staged.ensure_unclaimed(&inner.workspaces)?;
    let registered = (|| {
        if let Some((identity, expected)) = receipt {
            if inner
                .creations
                .read(identity)
                .map_err(map_create_error)?
                .as_ref()
                != Some(expected)
            {
                return Err(WorktreeError::unknown(
                    "Workspace creation receipt changed during provisioning",
                ));
            }
            inner
                .creations
                .claim(identity, "workspace", &request.workspace_id, false)
                .map_err(WorktreeError::unknown)?;
        }
        staged.register(
            &inner.paseo_home,
            &inner.projects,
            &inner.workspaces,
            request,
        )
    })();
    match registered {
        Ok(worktree) => Ok((worktree, publication)),
        Err(error) => {
            drop(publication);
            Err(rollback_created(
                &inner.workspaces,
                &inner.paseo_home,
                &staged.repo_root,
                &staged.created,
                error,
            ))
        }
    }
}

impl super::WorkspaceUpdatePublisher {
    pub(in crate::services) fn provision_agent_worktree(
        &self,
        request: &WorktreeRequest,
    ) -> Result<ProvisionedWorktree, WorktreeError> {
        // Standalone agents publish later, once their launch succeeds.
        provision_worktree_workspace(&self.inner, request, None).map(|(worktree, _)| worktree)
    }
}

fn prepare_worktree_workspace<'a>(
    paseo_home: &Path,
    projects: &ProjectRegistry,
    workspaces: &WorkspaceRegistry,
    locks: &'a super::KeyedLocks,
    request: &WorktreeRequest,
) -> Result<PreparedWorktree<'a>, WorktreeError> {
    let source_cwd = resolve_source_cwd(
        projects,
        request.cwd.as_deref(),
        request.project_id.as_deref(),
    )?;
    let git = GitClient {
        runner: SystemProcessRunner,
    };
    let (checkout, repo_root, worktrees_root) = resolve_repo(&git, &source_cwd, paseo_home)?;
    // Upstream resolves the creation intent, and with it the default base, from the repository
    // root (worktree-core.ts:85-110) and runs the git provisioning there too (worktree-core.ts:
    // 169-179); the source cwd only selects the mapped subdirectory and the seeded config.
    let repo_cwd = PathBuf::from(&repo_root);
    let (slug, source) = resolve_creation_intent(&repo_cwd, request)?;
    // Pick the destination before waiting. Two overlapping requests for the
    // same path must not turn into a second, suffixed checkout after the wait.
    let default_path = provisioning::resolve_default_worktree_path(
        &git,
        &repo_cwd,
        paseo_home,
        worktrees_root.as_deref(),
        &slug,
    )
    .map_err(map_create_error)?;
    let target = format!("create:{}/{}", git.worktree_project_hash(&repo_cwd), slug);
    let mut guard = CheckoutGuard {
        locks,
        _target: locks.gate(target).blocking_lock_owned(),
        checkout: None,
    };
    guard.follow(&default_path);
    if default_path.exists() {
        return Err(WorktreeError::unknown(format!(
            "Worktree already exists: {}",
            default_path.display()
        )));
    }
    let plugins = plugin::worktree_create_plugins(paseo_home).map_err(WorktreeError::unknown)?;
    let (created, auto_name) = if let Some(plugins) = &plugins {
        PluginCreation {
            workspaces,
            git: &git,
            plugins,
            repo: &repo_cwd,
            home: paseo_home,
            source_cwd: &source_cwd,
            source_checkout: &checkout.root_path,
        }
        .stage(&mut guard, &default_path, &slug, source)?
    } else {
        let auto_name = !matches!(
            source,
            WorktreeSource::CheckoutBranch { .. }
                | WorktreeSource::ChangeRequest {
                    branch_off: None,
                    ..
                }
        );
        (
            create_paseo_worktree_from_source(
                &git,
                &repo_cwd,
                &source_cwd,
                paseo_home,
                worktrees_root.as_deref(),
                &slug,
                source,
            )
            .map_err(map_create_error)?,
            auto_name,
        )
    };

    guard.follow(&created.worktree_root);
    let post_create = (|| {
        if let Some(plugins) = &plugins {
            plugins
                .run_worktree_create_after(json!({
                    "path": created.worktree_root,
                    "branch": created.branch_name,
                    "sourceCheckout": checkout.root_path,
                    "untrusted": created.untrusted_source.is_some(),
                }))
                .map_err(WorktreeError::unknown)?;
        }
        if request.branch_name.is_none()
            && auto_name
            && created.worktree_manager_plugin_id.is_none()
        {
            provisioning::write_first_agent_branch_auto_name_pending(
                &created.worktree_root,
                &created.branch_name,
            )
            .map_err(map_create_error)?;
        }
        if plugins.is_some() {
            provisioning::seed_paseo_config_file(&source_cwd, &created.workspace_cwd)
                .map_err(map_create_error)?;
        }
        prepare_source_project(
            paseo_home,
            projects,
            workspaces,
            request.project_id.as_deref(),
            &source_cwd.to_string_lossy(),
            &repo_root,
        )
    })();
    let project = post_create
        .map_err(|error| rollback_created(workspaces, paseo_home, &repo_root, &created, error))?;
    Ok(PreparedWorktree {
        _guard: guard,
        project,
        repo_root,
        created,
    })
}

struct PluginCreation<'a> {
    workspaces: &'a WorkspaceRegistry,
    git: &'a GitClient<SystemProcessRunner>,
    plugins: &'a plugin::WorktreePlugins,
    repo: &'a Path,
    home: &'a Path,
    source_cwd: &'a Path,
    source_checkout: &'a str,
}

impl PluginCreation<'_> {
    fn stage(
        &self,
        guard: &mut CheckoutGuard<'_>,
        default_path: &Path,
        slug: &str,
        source: WorktreeSource,
    ) -> Result<(CreatedWorktree, bool), WorktreeError> {
        let original_distrust = source_distrust(&source);
        let mut intent = match source {
            WorktreeSource::ChangeRequest {
                target,
                branch_off: Some(branch),
            } => provisioning::prepare_plugin_branch_off(self.git, self.repo, &target, branch)
                .map_err(map_create_error)?,
            other => other,
        };
        if let WorktreeSource::BranchOff { base_ref, .. } = &mut intent {
            *base_ref = provisioning::resolve_plugin_base_ref(self.git, self.repo, base_ref)
                .map_err(map_create_error)?;
        }
        let mut request = describe_intent(&intent);
        request["repoRoot"] = json!(self.repo);
        request["sourceCheckout"] = json!(self.source_checkout);
        request["slug"] = json!(slug);
        request["path"] = json!(default_path);
        let mut request = self
            .plugins
            .run_worktree_create_before(request)
            .map_err(WorktreeError::unknown)?;
        let mut source = transformed_intent(&request);
        restore_expected_shas(&mut source, &intent);
        let auto_name = matches!(source, WorktreeSource::BranchOff { .. });
        let untrusted_source = match original_distrust.or_else(|| source_distrust(&source)) {
            Some(source) => Some(source),
            None => self
                .git
                .worktree_ref_untrusted_source(self.repo, &source)
                .map_err(map_create_error)?,
        };
        let untrusted = untrusted_source.is_some();
        let mut path = PathBuf::from(request["path"].as_str().unwrap_or_default());
        guard.follow(&path);
        let mut manager = None;
        if self.plugins.has_worktree_managers() {
            let snapshot = provisioning::snapshot_worktree_manager(self.git, self.repo, &source)
                .map_err(map_create_error)?;
            request["untrusted"] = json!(untrusted);
            if let Some(sha) = &snapshot.head_sha {
                request["headSha"] = json!(sha);
            } else if let Some(base) = &snapshot.base_ref {
                request["baseRef"] = json!(base);
            }
            if let Some((id, returned)) = self
                .plugins
                .try_worktree_managers_create(request.clone())
                .map_err(WorktreeError::unknown)?
            {
                path = plugin::validate_worktree_path(Path::new(&returned), self.repo, true)
                    .map_err(|err| {
                        WorktreeError::unknown(format!("Plugin {id} worktree.create failed: {err}"))
                    })?;
                guard.follow(&path);
                manager = Some((id, snapshot));
            }
        }
        let options = WorktreeStageOptions {
            path: path.clone(),
            untrusted_source,
            manager: manager.clone(),
        };
        let slug = request["slug"].as_str().unwrap_or_default();
        match provisioning::stage_paseo_worktree(
            self.git,
            self.repo,
            self.source_cwd,
            slug,
            source,
            options,
        ) {
            Ok(created) => Ok((created, auto_name)),
            Err(err) => {
                let error = map_create_error(err);
                if let Some((id, snapshot)) = manager
                    && snapshot.can_rollback(self.git, self.repo, &path)
                {
                    let branch = current_branch(&path).ok().flatten();
                    return Err(rollback_unclaimed(self.workspaces, &path, error, || {
                        rollback_checkout(
                            self.home,
                            self.repo,
                            &path,
                            Some(&id),
                            branch.as_deref(),
                            untrusted,
                        )
                    }));
                }
                Err(error)
            }
        }
    }
}

fn source_distrust(source: &WorktreeSource) -> Option<UntrustedWorkspaceSource> {
    match source {
        WorktreeSource::ChangeRequest { target, .. } => target.untrusted_source(),
        _ => None,
    }
}

fn describe_intent(source: &WorktreeSource) -> Value {
    let mut value = match source {
        WorktreeSource::BranchOff {
            base_ref,
            branch_name,
            start_point,
        } => json!({
            "kind": "branch-off", "baseRef": base_ref, "branch": branch_name, "startPoint": start_point,
        }),
        WorktreeSource::CheckoutBranch { branch_name } => json!({
            "kind": "checkout-branch", "branch": branch_name,
        }),
        WorktreeSource::ChangeRequest { target, .. } => {
            let refs: Vec<_> = target
                .checkout_refs
                .iter()
                .map(|r| {
                    let mut entry = json!({"remoteRef": r.remote_ref});
                    if let Some(name) = &r.remote_name {
                        entry["remoteName"] = json!(name);
                    }
                    entry
                })
                .collect();
            json!({
                "kind": "checkout-change-request", "branch": target.local_branch_name,
                "baseRef": target.base_ref, "forge": target.forge, "changeRequestNumber": target.number,
                "headRef": target.head_ref, "headRepositoryOwner": target.head_repository_owner,
                "headRepository": target.head_repository, "checkoutRefs": refs,
                "pushRemoteUrl": target.push_remote_url, "trackOriginHead": target.track_origin_head.then_some(true),
            })
        }
    };
    value.as_object_mut().unwrap().retain(|_, v| !v.is_null());
    value
}

// The lifecycle boundary validates each complete replacement and strips unknown fields.
fn transformed_intent(request: &Value) -> WorktreeSource {
    let optional = |key: &str| request[key].as_str().map(str::to_owned);
    let branch_name = optional("branch").unwrap_or_default();
    let base_ref = optional("baseRef").unwrap_or_default();
    match request["kind"].as_str() {
        Some("branch-off") => WorktreeSource::BranchOff {
            branch_name,
            base_ref,
            start_point: optional("startPoint"),
        },
        Some("checkout-branch") => WorktreeSource::CheckoutBranch { branch_name },
        _ => {
            let number = request["changeRequestNumber"]
                .as_u64()
                .or_else(|| request["githubPrNumber"].as_u64())
                .unwrap_or_default();
            let checkout_refs = match request["checkoutRefs"].as_array() {
                Some(refs) => refs
                    .iter()
                    .map(|r| CheckoutRef {
                        remote_name: r["remoteName"].as_str().map(str::to_owned),
                        remote_ref: r["remoteRef"].as_str().unwrap_or_default().to_owned(),
                        expected_sha: None,
                    })
                    .collect(),
                None => vec![CheckoutRef {
                    remote_name: Some("origin".into()),
                    remote_ref: format!("refs/pull/{number}/head"),
                    expected_sha: None,
                }],
            };
            WorktreeSource::ChangeRequest {
                branch_off: None,
                target: Box::new(ChangeRequestCheckoutTarget {
                    forge: optional("forge").unwrap_or_else(|| "github".into()),
                    number,
                    base_ref,
                    head_ref: optional("headRef").unwrap_or_default(),
                    head_repository_owner: optional("headRepositoryOwner"),
                    head_repository: optional("headRepository"),
                    is_cross_repository: request["headRepository"]
                        .as_str()
                        .is_some_and(|r| !r.is_empty()),
                    local_branch_name: branch_name,
                    checkout_refs,
                    push_remote_url: optional("pushRemoteUrl"),
                    track_origin_head: request["trackOriginHead"].as_bool().unwrap_or(false),
                }),
            }
        }
    }
}

/// The plugin wire format carries no expected SHA, so carry it across the
/// describe/transform round trip for the candidates the plugin left unchanged.
fn restore_expected_shas(source: &mut WorktreeSource, original: &WorktreeSource) {
    let WorktreeSource::ChangeRequest { target, .. } = original else {
        return;
    };
    let WorktreeSource::ChangeRequest {
        target: restored, ..
    } = source
    else {
        return;
    };
    for candidate in &mut restored.checkout_refs {
        if candidate.expected_sha.is_some() {
            continue;
        }
        candidate.expected_sha = target
            .checkout_refs
            .iter()
            .find(|r| {
                r.remote_name.as_deref().unwrap_or("origin")
                    == candidate.remote_name.as_deref().unwrap_or("origin")
                    && r.remote_ref == candidate.remote_ref
            })
            .and_then(|r| r.expected_sha.clone());
    }
}

fn with_rollback(mut error: WorktreeError, result: io::Result<()>) -> WorktreeError {
    if let Err(failure) = result {
        error
            .message
            .push_str(&format!(" (rollback failed: {failure})"));
    }
    error
}

pub(super) fn rollback_checkout(
    home: &Path,
    repo: &Path,
    root: &Path,
    manager: Option<&str>,
    branch: Option<&str>,
    untrusted: bool,
) -> io::Result<()> {
    super::backing::assert_no_nested_linked_worktrees(root)?;
    if let Some(id) = manager
        && super::backing::try_manager_remove(
            home, id, repo, root, branch, "rollback", true, untrusted,
        )?
    {
        return Ok(());
    }
    if manager.is_some() {
        // A manager may have changed the registration during its remove hook.
        // Never fall back to recursive deletion if Git refuses the path.
        return git_stdout(
            repo,
            &["worktree", "remove", "--force", &root.to_string_lossy()],
        )
        .map(|_| ());
    }
    remove_worktree(repo, root);
    Ok(())
}

/// Undo a provisioned worktree whose agent could not be created.
pub(crate) fn rollback_provisioned_worktree(
    workspaces: &WorkspaceRegistry,
    provisioned: &ProvisionedWorktree,
) -> io::Result<()> {
    let record = &provisioned.workspace;
    rollback_checkout(
        &provisioned.paseo_home,
        &provisioned.repo_cwd,
        &provisioned.worktree_root,
        record.worktree_manager_plugin_id.as_deref(),
        record.branch.as_deref(),
        record.untrusted_source.is_some(),
    )?;
    workspaces
        .archive(&provisioned.workspace.workspace_id, iso8601_utc_now())
        .map(|_| ())
}

fn remove_worktree(repo_cwd: &Path, worktree_root: &Path) {
    let path = worktree_root.to_string_lossy().into_owned();
    let _ = run_git(repo_cwd, &["worktree", "remove", "--force", &path]);
    if worktree_root.exists() {
        let _ = std::fs::remove_dir_all(worktree_root);
    }
    let _ = run_git(repo_cwd, &["worktree", "prune"]);
}

/// Upstream `resolveWorktreeSourceCwd` (packages/server/src/server/workspace-source.ts:9).
fn resolve_source_cwd(
    projects: &ProjectRegistry,
    cwd: Option<&str>,
    project_id: Option<&str>,
) -> Result<PathBuf, WorktreeError> {
    if let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty()) {
        return Ok(PathBuf::from(super::resolve_directory_path(cwd)));
    }
    let Some(project_id) = project_id.filter(|id| !id.is_empty()) else {
        return Err(WorktreeError::new(
            "cwd or projectId is required for a worktree-backed workspace",
            SOURCE_REQUIRED_CODE,
        ));
    };
    let project = projects
        .get(project_id)
        .map_err(|error| {
            WorktreeError::unknown(format!("failed to read project registry: {error}"))
        })?
        .filter(|project| project.archived_at.as_option().is_none())
        .ok_or_else(|| {
            WorktreeError::new(
                format!("Project not found: {project_id}"),
                PROJECT_NOT_FOUND_CODE,
            )
        })?;
    Ok(PathBuf::from(expand_tilde(&project.root_path)))
}

/// Upstream `toIntentInput` + `resolveWorktreeCreationIntent` + slug selection
/// (worktree-core.ts:100-135, 192-224; resolve-worktree-creation-intent.ts:95-165).
fn resolve_creation_intent(
    repo_root: &Path,
    request: &WorktreeRequest,
) -> Result<(String, WorktreeSource), WorktreeError> {
    let requested_slug = request
        .worktree_slug
        .as_deref()
        .filter(|slug| !slug.is_empty())
        .map(normalize_worktree_slug)
        .transpose()?;

    let target = request
        .change_request
        .as_ref()
        .map(|pr| {
            pr.resolved
                .clone()
                .unwrap_or_else(|| {
                    pr.git
                        .resolve_worktree_pr(
                            repo_root,
                            pr.forge.as_deref(),
                            pr.number,
                            request.ref_name.as_deref(),
                        )
                        .map(Box::new)
                })
                .map_err(WorktreeError::unknown)
        })
        .transpose()?;
    if request.action != Some(WorktreeAction::BranchOff)
        && let Some(target) = target
    {
        let slug = match requested_slug {
            Some(slug) => slug,
            None => normalize_worktree_slug(&target.local_branch_name)?,
        };
        return Ok((
            slug,
            WorktreeSource::ChangeRequest {
                target,
                branch_off: None,
            },
        ));
    }

    if request.action == Some(WorktreeAction::Checkout) {
        let branch_name = request
            .ref_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                WorktreeError::new(
                    "action \"checkout\" requires refName or checkoutSource",
                    MISSING_CHECKOUT_TARGET_CODE,
                )
            })?
            .to_owned();
        let slug = match requested_slug {
            Some(slug) => slug,
            None => normalize_worktree_slug(&branch_name)?,
        };
        return Ok((slug, WorktreeSource::CheckoutBranch { branch_name }));
    }

    let requested_branch = request
        .branch_name
        .as_deref()
        .map(str::trim)
        .map(str::to_owned);
    let name_seed = match &requested_slug {
        Some(slug) => slug.clone(),
        None => normalize_worktree_slug(&create_name_id())?,
    };
    let branch_name = requested_branch.unwrap_or(name_seed);
    let slug = match requested_slug {
        Some(slug) => slug,
        None => normalize_worktree_slug(&branch_name)?,
    };
    if let Some(target) = target {
        return Ok((
            slug,
            WorktreeSource::ChangeRequest {
                target,
                branch_off: Some(branch_name),
            },
        ));
    }
    // A supplied base, even a blank one, is validated by the core; only an omitted one defaults.
    let base_ref = match request.ref_name.clone().or(request.base_branch.clone()) {
        Some(base) => base,
        None => resolve_repository_default_base_ref(repo_root)
            .map_err(|error| WorktreeError::unknown(error.to_string()))?
            .ok_or_else(|| WorktreeError::unknown("Unable to resolve repository default branch"))?,
    };
    Ok((
        slug,
        WorktreeSource::BranchOff {
            base_ref,
            branch_name,
            start_point: None,
        },
    ))
}

/// Upstream `normalizeWorktreeSlug` (worktree-core.ts:359-369).
fn normalize_worktree_slug(value: &str) -> Result<String, WorktreeError> {
    let slug = slugify(value);
    validate_branch_slug(&slug)
        .map_err(|error| WorktreeError::unknown(format!("Invalid worktree name: {error}")))?;
    Ok(slug)
}

// Word lists from mnemonic-id 3.2.7 (createNameId).
// The MIT License (MIT)
//
// Copyright (c) 2020 Mattias E. O. Andersson
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
#[rustfmt::skip]
const NAME_ADJECTIVES: &[&str] = &[
    "absurd", "admiring", "adoring", "afraid", "agitated", "alert", "aloof", "amazing",
    "amiable", "ancient", "angry", "animated", "anxious", "aquatic", "average", "awesome",
    "awful", "bad", "bawdy", "beefy", "big", "bitter", "black", "blissful",
    "blue", "blushing", "bold", "boring", "bouncy", "brave", "brawny", "breezy",
    "bright", "brown", "busy", "calm", "charming", "chatty", "cheerful", "chilly",
    "chosen", "civil", "clean", "clever", "clingy", "clumsy", "cold", "colorful",
    "colossal", "cowardly", "cranky", "crazy", "creepy", "cruel", "cuddly", "curly",
    "curvy", "cute", "dazzling", "decent", "demonic", "deranged", "devilish", "dirty",
    "dreamy", "drunk", "dry", "dull", "durable", "eager", "eatable", "elastic",
    "elderly", "electric", "elegant", "eloquent", "empty", "enhanced", "epic", "evil",
    "excited", "exciting", "exotic", "fabulous", "faded", "famed", "famous", "fancy",
    "fast", "fat", "fearless", "feeble", "festive", "fierce", "filthy", "finicky",
    "flaky", "flashy", "flawless", "flimsy", "fluffy", "flying", "focused", "foolish",
    "forlorn", "fragile", "frail", "frank", "frantic", "freezing", "fresh", "friendly",
    "frosty", "funny", "furry", "fuzzy", "gallant", "gentle", "giant", "gifted",
    "gigantic", "glorious", "glowing", "golden", "goofy", "gorgeous", "graceful", "gracious",
    "grand", "grateful", "gray", "greasy", "great", "greedy", "green", "grey",
    "groovy", "grumpy", "gullible", "hallowed", "handsome", "hanging", "hapless", "happy",
    "hard", "hardcore", "hardy", "harsh", "hateful", "heavy", "hellish", "helpful",
    "helpless", "heroic", "hesitant", "hideous", "hip", "holy", "homeless", "homely",
    "honest", "hopeful", "horrible", "hot", "huge", "hulking", "human", "humane",
    "humble", "humorous", "hungry", "hypnotic", "icky", "icy", "ideal", "idiotic",
    "ignorant", "illegal", "immense", "impolite", "infamous", "innocent", "itchy", "jaded",
    "jazzy", "jealous", "jittery", "jobless", "jolly", "jovial", "joyful", "joyous",
    "jubilant", "juicy", "jumpy", "just", "juvenile", "kind", "large", "laughing",
    "lavish", "lawful", "lazy", "lean", "learned", "legal", "legit", "lethal",
    "lewd", "light", "little", "long", "loud", "lousy", "loved", "lovely",
    "loyal", "lucid", "lucky", "lumpy", "lying", "macabre", "macho", "mad",
    "magical", "majestic", "maniacal", "married", "massive", "mean", "meaty", "meek",
    "mellow", "melodic", "melted", "merciful", "merry", "mighty", "military", "mindless",
    "modern", "modest", "moldy", "money", "moody", "moonlit", "moving", "mundane",
    "mushy", "musing", "mute", "naive", "nasty", "naughty", "neat", "needy",
    "nervous", "new", "nice", "nifty", "nimble", "noble", "noisy", "normal",
    "noxious", "obscene", "odd", "old", "orange", "ordinary", "organic", "outgoing",
    "pale", "paltry", "panicky", "parched", "peaceful", "peachy", "perfect", "pink",
    "placid", "plain", "plant", "plastic", "pleasant", "poetic", "polite", "poor",
    "popular", "potent", "powerful", "precious", "premium", "pretty", "prime", "prolific",
    "proud", "pumped", "punchy", "puny", "pure", "purple", "puzzled", "quaint",
    "quick", "quiet", "quirky", "rabid", "rad", "radical", "ragged", "rainy",
    "rampant", "rapid", "rare", "real", "rebel", "red", "regal", "regular",
    "relaxed", "relieved", "resolute", "rich", "rigid", "ripe", "roasted", "robust",
    "romantic", "rotten", "rough", "round", "royal", "rude", "rugged", "rural",
    "rustic", "ruthless", "salty", "sassy", "scared", "scary", "scrawny", "selfish",
    "serene", "serious", "shaggy", "shaky", "shallow", "sharp", "shiny", "shocking",
    "short", "showy", "shrewd", "shy", "silent", "silly", "simple", "sincere",
    "skillful", "skinny", "sleek", "sleepy", "slick", "slim", "slimy", "slippery",
    "slow", "small", "smart", "smelly", "smiling", "smooth", "snappy", "sneaky",
    "snobbish", "snotty", "snowy", "social", "soft", "soggy", "solid", "solitary",
    "somber", "sordid", "sour", "special", "spicy", "spiffy", "spiky", "spiteful",
    "splendid", "spooky", "spotless", "spotted", "spotty", "squalid", "stale", "sticky",
    "stiff", "stingy", "stoic", "strange", "striped", "strong", "stunning", "stupid",
    "suave", "subdued", "subtle", "sudden", "sulky", "supreme", "sweet", "swift",
    "talented", "tall", "tame", "tasty", "tearful", "tedious", "tender", "terrible",
    "terrific", "thankful", "thin", "thirsty", "tidy", "tiny", "tired", "torpid",
    "tough", "towering", "tranquil", "tricky", "ugly", "unarmed", "unbiased", "uneven",
    "unique", "unkempt", "unknown", "unlucky", "unruly", "unusual", "upbeat", "vengeful",
    "venomous", "vigorous", "violent", "warm", "wasteful", "weak", "wealthy", "wet",
    "white", "wicked", "wiggly", "wild", "wise", "witty", "wizardly", "worried",
    "worthy", "wrathful", "wretched", "yellow", "young", "youthful", "zealous",
];
#[rustfmt::skip]
const NAME_NOUNS: &[&str] = &[
    "albatross", "alpacka", "anaconda", "ape", "armadillo", "baboon", "badger", "bat",
    "bear", "beaver", "bedbug", "bird", "blobfish", "blowfish", "bobcat", "buffalo",
    "bulldog", "bullfrog", "bumblebee", "camel", "cat", "catfish", "cheetah", "chicken",
    "chipmunk", "cobra", "cougar", "cow", "crab", "crocodile", "deer", "dingo",
    "dinosaur", "dodo", "dog", "dolphin", "donkey", "dragon", "dragonfly", "duck",
    "dugong", "eagle", "eel", "elephant", "elk", "emu", "falcon", "ferret",
    "fireant", "fish", "flamingo", "fly", "fox", "frog", "gecko", "giraffe",
    "goat", "goose", "gopher", "gorilla", "hamster", "hedgehog", "hippo", "horse",
    "hound", "husky", "hyena", "impala", "insect", "jaguar", "jellyfish", "kangaroo",
    "kiwi", "koala", "kolibri", "ladybug", "lamprey", "leopard", "liger", "lion",
    "lionfish", "lizard", "llama", "lynx", "manatee", "mantis", "mayfly", "meerkat",
    "mole", "monkey", "moose", "moth", "mouse", "mule", "narwhal", "newt",
    "octopus", "ostrich", "otter", "owl", "panda", "panther", "parrot", "peacock",
    "pelican", "penguin", "pig", "piranha", "platypus", "pony", "porcupine", "pug",
    "puma", "quail", "rabbit", "racoon", "rat", "rhino", "robin", "scorpion",
    "seahorse", "seal", "shark", "sheep", "shrimp", "skunk", "sloth", "snail",
    "snake", "spider", "squid", "squirrel", "starfish", "stingray", "swan", "termite",
    "tiger", "toad", "turkey", "turtle", "unicorn", "vampirebat", "vulture", "walrus",
    "warthog", "wasp", "whale", "wolf", "wolverine", "wombat", "yak", "zebra",
];

fn create_name_id() -> String {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    let adjective = u16::from_be_bytes([bytes[0], bytes[1]]);
    let noun = u16::from_be_bytes([bytes[2], bytes[3]]);
    format!(
        "{}-{}",
        NAME_ADJECTIVES[usize::from(adjective) % NAME_ADJECTIVES.len()],
        NAME_NOUNS[usize::from(noun) % NAME_NOUNS.len()]
    )
}

fn map_create_error(error: io::Error) -> WorktreeError {
    let message = error.to_string();
    if error.kind() == io::ErrorKind::NotFound && message.starts_with("unknown branch") {
        WorktreeError::new(message, UNKNOWN_BRANCH_CODE)
    } else {
        WorktreeError::unknown(message)
    }
}

/// Upstream `createWorkspaceForWorktree` (workspace-provisioning-service.ts:324) with the
/// `created_worktree` placement (workspace-registry-model.ts:83).
fn register_worktree_workspace(
    project: &ProjectRecord,
    workspaces: &WorkspaceRegistry,
    request: &WorktreeRequest,
    repo_root: &str,
    created: &CreatedWorktree,
) -> Result<WorkspaceRecord, WorktreeError> {
    let now = iso8601_utc_now();
    let cwd = created.workspace_cwd.to_string_lossy().into_owned();
    let branch = Some(created.branch_name.clone()).filter(|branch| !branch.is_empty());
    let display_name = branch.clone().unwrap_or_else(|| cwd.clone());
    let mut record = create_workspace_record(
        project.project_id.clone(),
        cwd,
        WorkspaceKind::Worktree,
        display_name,
        now,
    );
    record.workspace_id = request.workspace_id.clone();
    record.branch = branch;
    record.worktree_manager_plugin_id = created.worktree_manager_plugin_id.clone();
    record.untrusted_source = created.untrusted_source.clone();
    record.worktree_root = Some(created.worktree_root.to_string_lossy().into_owned());
    record.base_branch = created.base_ref.clone();
    record.is_paseo_owned_worktree = true;
    record.main_repo_root = Some(repo_root.to_owned());
    record.title = request
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_owned);
    record.background = request.background;
    record.parent_workspace_id = request.parent_workspace_id.clone();
    if let Some(metadata) = &request.metadata {
        let patch: paseo_core::registry::JsonObject = metadata
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        apply_metadata_patch(&mut record.metadata, patch);
    }
    workspaces.upsert(record.clone()).map_err(|error| {
        WorktreeError::unknown(format!("failed to update workspace registry: {error}"))
    })?;
    Ok(record)
}

/// Upstream `resolveSourceProjectForWorktree` (workspace-provisioning-service.ts:369).
pub(super) fn resolve_source_project(
    paseo_home: &Path,
    projects: &ProjectRegistry,
    workspaces: &WorkspaceRegistry,
    project_id: Option<&str>,
    source_cwd: &str,
    repo_root: &str,
) -> Result<ProjectRecord, WorktreeError> {
    prepare_source_project(
        paseo_home, projects, workspaces, project_id, source_cwd, repo_root,
    )?
    .register(projects)
}

// Probe Git before entering the registration critical section. Re-read the
// selected project there so a concurrent rename survives and removal wins.
struct SourceProject {
    id: Option<String>,
    root: String,
    kind: ProjectKind,
    key: Option<String>,
}

fn prepare_source_project(
    home: &Path,
    projects: &ProjectRegistry,
    workspaces: &WorkspaceRegistry,
    project_id: Option<&str>,
    source_cwd: &str,
    repo_root: &str,
) -> Result<SourceProject, WorktreeError> {
    let existing = if let Some(id) = project_id {
        Some(active_project(projects, id)?)
    } else {
        let managed = |cwd| paseo_core::managed_workspace::scope(home, cwd).is_some();
        if managed(source_cwd) || managed(repo_root) {
            return Err(WorktreeError::unknown(
                "Cannot create a worktree from a projectless managed workspace directory",
            ));
        }
        let active = workspaces.list_active().map_err(map_create_error)?;
        let source = active
            .iter()
            .find(|workspace| are_equivalent_paths(&workspace.cwd, source_cwd))
            .or_else(|| {
                active
                    .iter()
                    .find(|workspace| are_equivalent_paths(&workspace.cwd, repo_root))
            });
        match source {
            Some(workspace) if workspace.project_id.is_none() => {
                return Err(WorktreeError::unknown(
                    "Cannot create a worktree from a projectless workspace without an explicit projectId",
                ));
            }
            Some(workspace) => projects.of_workspace(workspace).map_err(map_create_error)?,
            None => None,
        }
    };
    let (id, root) = match existing {
        Some(project) => (Some(project.project_id), project.root_path),
        None => (None, repo_root.to_owned()),
    };
    let git = GitClient {
        runner: SystemProcessRunner,
    };
    let checkout = git.checkout(Path::new(&root)).ok();
    let server_id = get_pid_lock_info(home)
        .ok()
        .flatten()
        .and_then(|info| info.server_id)
        .flatten();
    let key = derive_project_key_for_checkout(&root, checkout.as_ref(), server_id.as_deref());
    let kind = if id.is_none() || checkout.is_some() {
        ProjectKind::Git
    } else {
        ProjectKind::NonGit
    };
    Ok(SourceProject {
        id,
        root,
        kind,
        key,
    })
}

fn active_project(projects: &ProjectRegistry, id: &str) -> Result<ProjectRecord, WorktreeError> {
    let project = projects.get(id).map_err(map_create_error)?.ok_or_else(|| {
        WorktreeError::new(format!("Unknown project: {id}"), PROJECT_NOT_FOUND_CODE)
    })?;
    if project.archived_at.as_option().is_some() {
        return Err(WorktreeError::new(
            format!("Archived project: {id}"),
            PROJECT_NOT_FOUND_CODE,
        ));
    }
    Ok(project)
}

impl SourceProject {
    fn register(&self, projects: &ProjectRegistry) -> Result<ProjectRecord, WorktreeError> {
        let registry_error = |error: io::Error| {
            WorktreeError::unknown(format!("failed to update project registry: {error}"))
        };
        let Some(id) = &self.id else {
            return get_or_create_active_project(
                projects,
                ProjectAllocationInput {
                    root_path: self.root.clone(),
                    kind: self.kind,
                    display_name: last_path_segment(&self.root),
                    project_key: self.key.clone(),
                    timestamp: iso8601_utc_now(),
                },
            )
            .map_err(registry_error);
        };
        let project = active_project(projects, id)?;
        if project.root_path != self.root {
            return Err(WorktreeError::unknown(
                "Project root changed during provisioning",
            ));
        }
        if project.kind == self.kind && project.project_key == self.key {
            return Ok(project);
        }
        projects
            .update_with(id, |record| {
                record.kind = self.kind;
                record.project_key.clone_from(&self.key);
                record.updated_at = iso8601_utc_now();
            })
            .map_err(registry_error)?
            .ok_or_else(|| WorktreeError::new("Project not found", PROJECT_NOT_FOUND_CODE))
    }
}

/// Every git command here is bounded, so a hung checkout (a stalled
/// credential helper or network filesystem) cannot hold a refresh or a
/// creation forever.
const WORKTREE_GIT_TIMEOUT: Duration = Duration::from_secs(120);

fn run_git(cwd: &Path, args: &[&str]) -> io::Result<Output> {
    crate::services::process::run_bounded_raw("git", args, cwd, None, WORKTREE_GIT_TIMEOUT)
}

pub(super) fn git_stdout(cwd: &Path, args: &[&str]) -> io::Result<String> {
    let output = run_git(cwd, args)?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Upstream `readRefs` snapshot (utils/worktree-base-ref.ts:22).
pub(crate) struct RefSnapshot {
    pub(crate) refs: HashSet<String>,
    upstreams: HashMap<String, String>,
    /// Remote name to the ref its `HEAD` points at, ordered by remote name.
    heads: BTreeMap<String, String>,
    /// Configured remotes, longest name first.
    pub(crate) remotes: Vec<String>,
}

impl RefSnapshot {
    pub(crate) fn read(cwd: &Path) -> io::Result<Self> {
        let listing = git_stdout(
            cwd,
            &[
                "for-each-ref",
                "--format=%(refname)%00%(symref)%00%(upstream)%00%(upstream:remoteref)",
                "refs/heads/",
                "refs/remotes/",
            ],
        )?;
        let mut remotes: Vec<String> = git_stdout(cwd, &["remote"])?
            .lines()
            .filter(|remote| !remote.is_empty())
            .map(str::to_owned)
            .collect();
        remotes.sort_by(|left, right| right.len().cmp(&left.len()).then_with(|| left.cmp(right)));
        let mut refs = HashSet::new();
        let mut upstreams = HashMap::new();
        let mut symrefs = Vec::new();
        for line in listing.lines().filter(|line| !line.is_empty()) {
            let mut fields = line.split('\0');
            let reference = fields.next().unwrap_or_default().to_owned();
            let symref = fields.next().unwrap_or_default();
            let upstream = fields.next().unwrap_or_default();
            let upstream_source = fields.next().unwrap_or_default();
            if !symref.is_empty() {
                symrefs.push((reference.clone(), symref.to_owned()));
            }
            // A branch stands for its upstream only when the remote branch has the same name.
            if !upstream.is_empty() && upstream_source == reference {
                upstreams.insert(reference.clone(), upstream.to_owned());
            }
            refs.insert(reference);
        }
        let mut heads = BTreeMap::new();
        for (reference, target) in symrefs {
            let Some(remote) = reference
                .strip_prefix("refs/remotes/")
                .and_then(|rest| rest.strip_suffix("/HEAD"))
            else {
                continue;
            };
            if target.starts_with("refs/remotes/") && refs.contains(&target) {
                heads.insert(remote.to_owned(), target);
            }
        }
        Ok(Self {
            refs,
            upstreams,
            heads,
            remotes,
        })
    }

    pub(crate) fn tracked(&self, branch: &str) -> Option<String> {
        self.upstreams
            .get(&format!("refs/heads/{branch}"))
            .filter(|upstream| {
                upstream.starts_with("refs/remotes/") && self.refs.contains(*upstream)
            })
            .cloned()
    }

    pub(super) fn remote_for_branch(&self, branch: &str) -> Option<String> {
        let cached = |remote: &str| {
            let reference = format!("refs/remotes/{remote}/{branch}");
            self.refs.contains(&reference).then_some(reference)
        };
        if let Some(origin) = cached("origin") {
            return Some(origin);
        }
        let matches: Vec<String> = self
            .remotes
            .iter()
            .filter_map(|remote| cached(remote))
            .collect();
        (matches.len() == 1).then(|| matches[0].clone())
    }
}

pub(super) fn current_branch(cwd: &Path) -> io::Result<Option<String>> {
    let output = run_git(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    if !output.status.success() {
        return Ok(None);
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok((!branch.is_empty()).then_some(branch))
}

/// Upstream `resolveRepositoryDefaultBaseRef` / `defaultRef` (utils/worktree-base-ref.ts:76-121):
/// the ref a new branch starts from when the request names no base.
fn resolve_repository_default_base_ref(cwd: &Path) -> io::Result<Option<String>> {
    repository_default_base_ref(&RefSnapshot::read(cwd)?, cwd)
}

/// [`resolve_repository_default_base_ref`] over refs the caller already read.
pub(crate) fn repository_default_base_ref(
    snapshot: &RefSnapshot,
    cwd: &Path,
) -> io::Result<Option<String>> {
    if let Some(origin) = snapshot.heads.get("origin") {
        let branch = origin
            .strip_prefix("refs/remotes/origin/")
            .unwrap_or(origin);
        return Ok(Some(
            snapshot.tracked(branch).unwrap_or_else(|| origin.clone()),
        ));
    }
    if snapshot.heads.len() == 1 {
        return Ok(snapshot.heads.values().next().cloned());
    }
    if snapshot.heads.len() > 1 {
        let current = current_branch(cwd)?;
        let preferred: HashSet<String> = CONVENTIONAL_BRANCHES
            .iter()
            .map(|branch| (*branch).to_owned())
            .chain(current)
            .filter_map(|branch| snapshot.tracked(&branch))
            .filter_map(|reference| {
                snapshot
                    .heads
                    .iter()
                    .find(|(remote, _)| reference.starts_with(&format!("refs/remotes/{remote}/")))
                    .map(|(_, target)| target.clone())
            })
            .collect();
        if preferred.len() == 1 {
            return Ok(preferred.into_iter().next());
        }
        return Ok(snapshot
            .heads
            .get("upstream")
            .or_else(|| snapshot.heads.values().next())
            .cloned());
    }
    for branch in CONVENTIONAL_BRANCHES {
        if let Some(reference) = snapshot
            .tracked(branch)
            .or_else(|| snapshot.remote_for_branch(branch))
        {
            return Ok(Some(reference));
        }
    }
    let locals: Vec<&String> = snapshot
        .refs
        .iter()
        .filter(|reference| reference.starts_with("refs/heads/"))
        .collect();
    let conventional_local = CONVENTIONAL_BRANCHES
        .iter()
        .find(|branch| snapshot.refs.contains(&format!("refs/heads/{branch}")));
    let selected = if let Some(branch) = conventional_local {
        Some(format!("refs/heads/{branch}"))
    } else if locals.len() == 1 {
        Some(locals[0].clone())
    } else {
        current_branch(cwd)?
            .map(|branch| format!("refs/heads/{branch}"))
            .filter(|reference| snapshot.refs.contains(reference))
    };
    Ok(selected.map(|selected| {
        let branch = selected.strip_prefix("refs/heads/").unwrap_or(&selected);
        snapshot.tracked(branch).unwrap_or_else(|| selected.clone())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let output = run_git(dir, args).expect("git must run");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(dir: &Path, branch: &str) {
        git(dir, &["init", "-b", branch]);
        git(dir, &["config", "user.email", "test@example.com"]);
        git(dir, &["config", "user.name", "Test"]);
        std::fs::write(dir.join("README.md"), "root").expect("write README");
        git(dir, &["add", "."]);
        git(dir, &["commit", "-m", "init"]);
    }

    #[test]
    fn default_base_ref_prefers_conventional_local_branch() {
        let repo = tempfile::tempdir().expect("temp repo");
        init_repo(repo.path(), "main");
        git(repo.path(), &["checkout", "-b", "feature"]);
        assert_eq!(
            resolve_repository_default_base_ref(repo.path()).expect("default base"),
            Some("refs/heads/main".to_owned())
        );
    }

    #[test]
    fn default_base_ref_uses_current_branch_without_conventional_name() {
        let repo = tempfile::tempdir().expect("temp repo");
        init_repo(repo.path(), "work");
        git(repo.path(), &["branch", "other"]);
        assert_eq!(
            resolve_repository_default_base_ref(repo.path()).expect("default base"),
            Some("refs/heads/work".to_owned())
        );
    }

    #[test]
    fn default_base_ref_prefers_origin_head() {
        let origin = tempfile::tempdir().expect("temp origin");
        let repo = tempfile::tempdir().expect("temp repo");
        git(origin.path(), &["init", "--bare", "-b", "trunk"]);
        init_repo(repo.path(), "trunk");
        let origin_path = origin.path().to_string_lossy().into_owned();
        git(repo.path(), &["remote", "add", "origin", &origin_path]);
        git(repo.path(), &["push", "origin", "trunk"]);
        git(repo.path(), &["remote", "set-head", "origin", "trunk"]);
        assert_eq!(
            resolve_repository_default_base_ref(repo.path()).expect("default base"),
            Some("refs/remotes/origin/trunk".to_owned())
        );
    }

    fn git_output(dir: &Path, args: &[&str]) -> String {
        String::from_utf8_lossy(
            run_git(dir, args)
                .expect("git must run")
                .stdout
                .trim_ascii(),
        )
        .into_owned()
    }

    fn worktree_request(cwd: &Path, slug: &str) -> WorktreeRequest {
        WorktreeRequest {
            cwd: Some(cwd.to_string_lossy().into_owned()),
            project_id: None,
            worktree_slug: Some(slug.to_owned()),
            action: None,
            ref_name: None,
            base_branch: None,
            branch_name: None,
            change_request: None,
            workspace_id: paseo_core::registry::generate_workspace_id(),
            title: None,
            metadata: None,
            background: false,
            parent_workspace_id: None,
        }
    }

    fn provision(
        home: &Path,
        registries: &crate::services::SharedRegistries,
        request: &WorktreeRequest,
    ) -> Result<ProvisionedWorktree, WorktreeError> {
        let locks = super::super::KeyedLocks::default();
        let staged = prepare_worktree_workspace(
            home,
            &registries.projects,
            &registries.workspaces,
            &locks,
            request,
        )?;
        staged.ensure_unclaimed(&registries.workspaces)?;
        staged
            .register(home, &registries.projects, &registries.workspaces, request)
            .map_err(|error| {
                rollback_created(
                    &registries.workspaces,
                    home,
                    &staged.repo_root,
                    &staged.created,
                    error,
                )
            })
    }

    fn registered_worktree_count(repo: &Path) -> usize {
        git_output(repo, &["worktree", "list", "--porcelain"])
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count()
    }

    #[cfg(unix)]
    #[test]
    fn subdirectory_symlinked_outside_on_target_branch_is_rejected_before_seeding() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let repo = tempfile::tempdir().expect("temp repo");
        let outside = tempfile::tempdir().expect("temp outside directory");
        init_repo(repo.path(), "main");
        let sub = repo.path().join("sub");
        std::fs::create_dir(&sub).expect("create subdirectory");
        std::fs::write(sub.join("paseo.json"), "{}").expect("write paseo.json");
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-m", "sub"]);
        git(repo.path(), &["checkout", "-b", "escape"]);
        git(repo.path(), &["rm", "-r", "-q", "sub"]);
        std::os::unix::fs::symlink(outside.path(), &sub).expect("symlink subdirectory");
        git(repo.path(), &["add", "sub"]);
        git(repo.path(), &["commit", "-m", "escape"]);
        git(repo.path(), &["checkout", "main"]);
        assert!(sub.join("paseo.json").is_file(), "main keeps the real dir");

        let registries = crate::services::SharedRegistries::new(home.path());
        let mut request = worktree_request(&sub, "escape");
        request.action = Some(WorktreeAction::Checkout);
        request.ref_name = Some("escape".to_owned());
        let error = provision(home.path(), &registries, &request)
            .expect_err("a subdirectory resolving outside the worktree must be rejected");

        assert!(
            error.message.contains("resolves outside the new worktree"),
            "unexpected error: {}",
            error.message
        );
        assert_eq!(
            std::fs::read_dir(outside.path())
                .expect("read outside directory")
                .count(),
            0,
            "nothing may be written outside the worktree"
        );
        assert!(
            registries
                .workspaces
                .list_active()
                .expect("list workspaces")
                .is_empty(),
            "no workspace may be registered"
        );
        assert_eq!(registered_worktree_count(repo.path()), 1);
        let worktrees = home.path().join("worktrees");
        let leftovers: Vec<PathBuf> = std::fs::read_dir(&worktrees)
            .map(|projects| {
                projects
                    .flat_map(|project| {
                        std::fs::read_dir(project.expect("project entry").path())
                            .expect("project dir")
                    })
                    .map(|entry| entry.expect("worktree entry").path())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            leftovers.is_empty(),
            "worktree must be rolled back: {leftovers:?}"
        );
    }

    #[test]
    fn branch_off_from_owned_worktree_defaults_to_main_checkout_base() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let repo = tempfile::tempdir().expect("temp repo");
        init_repo(repo.path(), "work");
        git(repo.path(), &["branch", "other"]);
        let registries = crate::services::SharedRegistries::new(home.path());

        let first = provision(
            home.path(),
            &registries,
            &worktree_request(repo.path(), "feat-one"),
        )
        .expect("first worktree");
        assert_eq!(
            first.workspace.base_branch.as_deref(),
            Some("refs/heads/work")
        );
        let first_cwd = PathBuf::from(&first.workspace.cwd);
        std::fs::write(first_cwd.join("feature.txt"), "feature").expect("write feature");
        git(&first_cwd, &["add", "."]);
        git(&first_cwd, &["commit", "-m", "feature"]);

        let second = provision(
            home.path(),
            &registries,
            &worktree_request(&first_cwd, "feat-two"),
        )
        .expect("second worktree");
        assert_eq!(
            second.workspace.base_branch.as_deref(),
            Some("refs/heads/work"),
            "the default base comes from the main checkout, not the source worktree"
        );
        assert_eq!(
            git_output(Path::new(&second.workspace.cwd), &["rev-parse", "HEAD"]),
            git_output(repo.path(), &["rev-parse", "refs/heads/work"])
        );
    }

    /// A clone of a bare origin whose `main` advanced after the clone's last fetch.
    /// Returns (origin, pusher, clone parent) and the clone path.
    fn clone_behind_origin() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        tempfile::TempDir,
        PathBuf,
        String,
    ) {
        let origin = tempfile::tempdir().expect("temp origin");
        let pusher = tempfile::tempdir().expect("temp pusher");
        let parent = tempfile::tempdir().expect("temp clone parent");
        git(origin.path(), &["init", "--bare", "-b", "main"]);
        init_repo(pusher.path(), "main");
        let origin_path = origin.path().to_string_lossy().into_owned();
        git(pusher.path(), &["remote", "add", "origin", &origin_path]);
        git(pusher.path(), &["push", "origin", "main"]);
        git(parent.path(), &["clone", "-q", &origin_path, "clone"]);
        let clone = parent.path().join("clone");
        let cached = git_output(&clone, &["rev-parse", "refs/remotes/origin/main"]);
        std::fs::write(pusher.path().join("next.txt"), "next").expect("write next");
        git(pusher.path(), &["add", "."]);
        git(pusher.path(), &["commit", "-m", "advance"]);
        git(pusher.path(), &["push", "origin", "main"]);
        (origin, pusher, parent, clone, cached)
    }

    #[test]
    fn remote_tracking_base_is_refreshed_before_branching_off() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let (_origin, pusher, _parent, clone, cached) = clone_behind_origin();
        let advanced = git_output(pusher.path(), &["rev-parse", "HEAD"]);
        assert_ne!(cached, advanced);
        let registries = crate::services::SharedRegistries::new(home.path());

        let created = provision(home.path(), &registries, &worktree_request(&clone, "fresh"))
            .expect("worktree from the refreshed remote base");
        assert_eq!(
            created.workspace.base_branch.as_deref(),
            Some("refs/remotes/origin/main")
        );
        assert_eq!(
            git_output(Path::new(&created.workspace.cwd), &["rev-parse", "HEAD"]),
            advanced,
            "the new branch starts at the remote's current tip"
        );
    }

    #[test]
    fn branch_off_from_owned_worktree_refreshes_base_from_main_checkout_remote() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let (origin, pusher, parent, clone, _cached) = clone_behind_origin();
        let registries = crate::services::SharedRegistries::new(home.path());
        let source = provision(
            home.path(),
            &registries,
            &worktree_request(&clone, "source"),
        )
        .expect("source worktree");
        let source_cwd = PathBuf::from(&source.workspace.cwd);

        // A different server whose `main` is unrelated to origin's.
        let decoy = parent.path().join("decoy.git");
        let decoy_path = decoy.to_string_lossy().into_owned();
        git(
            parent.path(),
            &["init", "-q", "--bare", "-b", "main", &decoy_path],
        );
        let decoy_seed = parent.path().join("decoy-seed");
        std::fs::create_dir(&decoy_seed).expect("create decoy seed");
        init_repo(&decoy_seed, "main");
        git(&decoy_seed, &["remote", "add", "origin", &decoy_path]);
        git(&decoy_seed, &["push", "-q", "origin", "main"]);
        let decoy_tip = git_output(&decoy_seed, &["rev-parse", "HEAD"]);

        // Origin advances after the source worktree was created.
        std::fs::write(pusher.path().join("latest.txt"), "latest").expect("write latest");
        git(pusher.path(), &["add", "."]);
        git(pusher.path(), &["commit", "-m", "latest"]);
        git(pusher.path(), &["push", "origin", "main"]);
        let latest = git_output(pusher.path(), &["rev-parse", "HEAD"]);
        assert_ne!(latest, decoy_tip);

        // Only the source worktree's checkout rewrites origin's URL to the decoy server.
        let origin_path = origin.path().to_string_lossy().into_owned();
        git(&clone, &["config", "extensions.worktreeConfig", "true"]);
        git(
            &source_cwd,
            &[
                "config",
                "--worktree",
                &format!("url.{decoy_path}.insteadOf"),
                &origin_path,
            ],
        );
        assert_eq!(
            git_output(&source_cwd, &["remote", "get-url", "origin"]),
            decoy_path
        );
        assert_eq!(
            git_output(&clone, &["remote", "get-url", "origin"]),
            origin_path
        );

        let created = provision(
            home.path(),
            &registries,
            &worktree_request(&source_cwd, "from-source"),
        )
        .expect("worktree branched off from the owned worktree");
        assert_eq!(
            created.workspace.base_branch.as_deref(),
            Some("refs/remotes/origin/main")
        );
        assert_eq!(
            git_output(Path::new(&created.workspace.cwd), &["rev-parse", "HEAD"]),
            latest,
            "the base is refreshed from the main checkout's remote, not the source worktree's"
        );
    }

    /// Upstream worktree-core.posix.test.ts:481-509: a bare repository whose only checkouts are
    /// Paseo-owned provisions at the bare git directory.
    #[test]
    fn worktree_from_owned_checkout_of_bare_repository_provisions_at_bare_root() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let parent = tempfile::tempdir().expect("temp parent");
        let seed = parent.path().join("seed");
        std::fs::create_dir(&seed).expect("create seed");
        init_repo(&seed, "main");
        let bare = parent.path().join("repo.git");
        git(
            parent.path(),
            &[
                "clone",
                "--bare",
                "-q",
                &seed.to_string_lossy(),
                &bare.to_string_lossy(),
            ],
        );
        git(&bare, &["config", "user.email", "test@example.com"]);
        git(&bare, &["config", "user.name", "Test"]);
        let bare = std::fs::canonicalize(&bare).expect("canonical bare repository");
        let main_tip = git_output(&bare, &["rev-parse", "refs/heads/main"]);

        let git_client = GitClient {
            runner: SystemProcessRunner,
        };
        let first = paseo_core::workspace_provisioning::create_paseo_worktree(
            &git_client,
            &bare,
            home.path(),
            None,
            "first",
            WorktreeSource::BranchOff {
                base_ref: "refs/heads/main".to_owned(),
                branch_name: "first".to_owned(),
                start_point: None,
            },
        )
        .expect("first worktree from the bare repository");
        let first_cwd = first.workspace_cwd.clone();
        std::fs::create_dir(first_cwd.join("sub")).expect("create sub");
        std::fs::write(first_cwd.join("sub").join("feature.txt"), "feature")
            .expect("write feature");
        git(&first_cwd, &["add", "."]);
        git(&first_cwd, &["commit", "-q", "-m", "feature"]);
        assert_eq!(registered_worktree_count(&bare), 2);

        let registries = crate::services::SharedRegistries::new(home.path());
        let second = provision(
            home.path(),
            &registries,
            &worktree_request(&first_cwd, "second"),
        )
        .expect("worktree from a checkout of a bare repository");
        let second_root = second.worktree_root.clone();
        assert_eq!(
            second
                .workspace
                .main_repo_root
                .as_deref()
                .map(PathBuf::from),
            Some(bare.clone()),
            "the bare git directory is the repository root"
        );
        assert_eq!(
            second.workspace.base_branch.as_deref(),
            Some("refs/heads/main")
        );
        assert_eq!(
            git_output(Path::new(&second.workspace.cwd), &["rev-parse", "HEAD"]),
            main_tip,
            "the new branch starts at the bare repository's main"
        );
        assert_eq!(
            std::fs::read_to_string(Path::new(&second.workspace.cwd).join("README.md"))
                .expect("read README"),
            "root"
        );
        assert!(!Path::new(&second.workspace.cwd).join("sub").exists());
        assert_eq!(registered_worktree_count(&bare), 3);

        rollback_provisioned_worktree(&registries.workspaces, &second).expect("rollback");
        assert!(!second_root.exists(), "the rolled back worktree is removed");
        assert_eq!(registered_worktree_count(&bare), 2);
        assert!(
            registries
                .workspaces
                .list_active()
                .expect("list workspaces")
                .is_empty(),
            "the rolled back workspace is archived"
        );

        // A failure after `git worktree add` at the bare root rolls the worktree and branch back.
        let error = provision(
            home.path(),
            &registries,
            &worktree_request(&first_cwd.join("sub"), "third"),
        )
        .expect_err("the subdirectory is missing on the base branch");
        assert!(
            error
                .message
                .contains("selected project subdirectory does not exist"),
            "unexpected error: {}",
            error.message
        );
        assert_eq!(registered_worktree_count(&bare), 2);
        assert!(
            !run_git(
                &bare,
                &["show-ref", "--verify", "--quiet", "refs/heads/third"]
            )
            .expect("git must run")
            .status
            .success(),
            "the branch created for the failed worktree is deleted"
        );
        let project_dir = first.worktree_root.parent().expect("project directory");
        assert!(!project_dir.join("third").exists());
    }

    #[test]
    fn unreachable_remote_falls_back_to_cached_tracking_ref() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let (_origin, _pusher, parent, clone, cached) = clone_behind_origin();
        let missing = parent.path().join("missing-origin.git");
        git(
            &clone,
            &["remote", "set-url", "origin", &missing.to_string_lossy()],
        );
        let registries = crate::services::SharedRegistries::new(home.path());

        let created = provision(
            home.path(),
            &registries,
            &worktree_request(&clone, "cached"),
        )
        .expect("worktree from the cached remote base");
        assert_eq!(
            git_output(Path::new(&created.workspace.cwd), &["rev-parse", "HEAD"]),
            cached
        );
    }

    #[test]
    fn checkout_without_ref_is_a_missing_checkout_target() {
        let request = WorktreeRequest {
            cwd: None,
            project_id: None,
            worktree_slug: None,
            action: Some(WorktreeAction::Checkout),
            ref_name: Some("  ".to_owned()),
            base_branch: None,
            branch_name: None,
            change_request: None,
            workspace_id: "wks_0000000000000000".to_owned(),
            title: None,
            metadata: None,
            background: false,
            parent_workspace_id: None,
        };
        let error =
            resolve_creation_intent(Path::new("/"), &request).expect_err("checkout needs a branch");
        assert_eq!(error.code, MISSING_CHECKOUT_TARGET_CODE);
    }

    #[test]
    fn plugin_intent_round_trip_restores_expected_shas_for_unchanged_candidates() {
        let source = WorktreeSource::ChangeRequest {
            branch_off: None,
            target: Box::new(ChangeRequestCheckoutTarget {
                forge: "gitea".into(),
                number: 42,
                base_ref: "main".into(),
                head_ref: "feature".into(),
                head_repository_owner: Some("forker".into()),
                head_repository: Some("fork".into()),
                is_cross_repository: true,
                local_branch_name: "feature".into(),
                checkout_refs: vec![
                    CheckoutRef {
                        remote_name: Some("origin".into()),
                        remote_ref: "refs/pull/42/head".into(),
                        expected_sha: None,
                    },
                    CheckoutRef {
                        remote_name: Some("upstream".into()),
                        remote_ref: "refs/pull/42/head".into(),
                        expected_sha: Some("abc123".into()),
                    },
                ],
                push_remote_url: None,
                track_origin_head: false,
            }),
        };

        let request = describe_intent(&source);
        assert!(
            request["checkoutRefs"]
                .as_array()
                .expect("checkoutRefs")
                .iter()
                .all(|entry| entry.get("expectedSha").is_none()),
            "the plugin wire format must stay unchanged: {request}"
        );
        let mut unchanged = transformed_intent(&request);
        restore_expected_shas(&mut unchanged, &source);
        let WorktreeSource::ChangeRequest { target, .. } = unchanged else {
            panic!("expected a change request intent");
        };
        assert_eq!(
            target
                .checkout_refs
                .iter()
                .map(|r| r.expected_sha.as_deref())
                .collect::<Vec<_>>(),
            vec![None, Some("abc123")]
        );

        let mut changed_request = describe_intent(&source);
        changed_request["checkoutRefs"][1]["remoteRef"] = json!("refs/heads/other");
        let mut changed = transformed_intent(&changed_request);
        restore_expected_shas(&mut changed, &source);
        let WorktreeSource::ChangeRequest { target, .. } = changed else {
            panic!("expected a change request intent");
        };
        assert_eq!(
            target
                .checkout_refs
                .iter()
                .map(|r| r.expected_sha.as_deref())
                .collect::<Vec<_>>(),
            vec![None, None]
        );

        let source = WorktreeSource::ChangeRequest {
            branch_off: None,
            target: Box::new(ChangeRequestCheckoutTarget {
                forge: "gitea".into(),
                number: 42,
                base_ref: "main".into(),
                head_ref: "feature".into(),
                head_repository_owner: Some("forker".into()),
                head_repository: Some("fork".into()),
                is_cross_repository: true,
                local_branch_name: "feature".into(),
                checkout_refs: vec![CheckoutRef {
                    remote_name: Some("origin".into()),
                    remote_ref: "refs/pull/42/head".into(),
                    expected_sha: Some("def456".into()),
                }],
                push_remote_url: None,
                track_origin_head: false,
            }),
        };
        let mut request = describe_intent(&source);
        let entry = request["checkoutRefs"][0]
            .as_object_mut()
            .expect("checkout ref entry");
        assert_eq!(entry.remove("remoteName"), Some(json!("origin")));
        let mut restored = transformed_intent(&request);
        restore_expected_shas(&mut restored, &source);
        let WorktreeSource::ChangeRequest { target, .. } = restored else {
            panic!("expected a change request intent");
        };
        assert_eq!(target.checkout_refs[0].remote_name, None);
        assert_eq!(
            target.checkout_refs[0].expected_sha.as_deref(),
            Some("def456"),
            "an omitted remoteName defaults to origin when matching candidates"
        );
    }
}
