//! Persisted-record to wire-descriptor projection, matching upstream
//! `describeWorkspaceRecord`, `checkoutFromPersistedWorkspacePlacement`, and
//! the workspace-directory status resolution for workspaces without agents.

use paseo_core::paths::last_path_segment;
use paseo_core::registry::{ProjectRecord, WorkspaceRecord, derive_workspace_display_name};
use paseo_protocol::json::OptionalNullable;
use paseo_protocol::workspace::{ProjectCheckoutLite, ProjectPlacement, WorkspaceDescriptor};
use paseo_protocol::{ProjectKind, RequiredNullable, WorkspaceKind, WorkspaceStatus};

use crate::services::git::WorkspaceGitSnapshot;

pub(crate) fn resolve_project_display_name(record: &ProjectRecord) -> String {
    record
        .custom_name
        .clone()
        .unwrap_or_else(|| record.display_name.clone())
}

pub(crate) fn resolve_workspace_display_name(record: &WorkspaceRecord) -> String {
    record
        .title
        .clone()
        .unwrap_or_else(|| record.display_name.clone())
}

fn map_project_kind(kind: paseo_core::registry::ProjectKind) -> ProjectKind {
    match kind {
        paseo_core::registry::ProjectKind::Git => ProjectKind::Git,
        paseo_core::registry::ProjectKind::NonGit => ProjectKind::NonGit,
    }
}

fn map_workspace_kind(kind: paseo_core::registry::WorkspaceKind) -> WorkspaceKind {
    match kind {
        paseo_core::registry::WorkspaceKind::Directory => WorkspaceKind::Directory,
        paseo_core::registry::WorkspaceKind::LocalCheckout => WorkspaceKind::LocalCheckout,
        paseo_core::registry::WorkspaceKind::Worktree => WorkspaceKind::Worktree,
    }
}

fn optional_nullable<T>(value: Option<T>) -> OptionalNullable<T> {
    match value {
        Some(value) => OptionalNullable::Value(value),
        None => OptionalNullable::Null,
    }
}

pub(crate) fn checkout_from_placement(workspace: &WorkspaceRecord) -> ProjectCheckoutLite {
    if workspace.kind == paseo_core::registry::WorkspaceKind::Directory {
        return ProjectCheckoutLite {
            cwd: workspace.cwd.clone(),
            is_git: false,
            current_branch: RequiredNullable::null(),
            remote_url: RequiredNullable::null(),
            worktree_root: RequiredNullable::null(),
            is_paseo_owned_worktree: false,
            main_repo_root: RequiredNullable::null(),
        };
    }
    ProjectCheckoutLite {
        cwd: workspace.cwd.clone(),
        is_git: true,
        current_branch: RequiredNullable::from(workspace.branch.clone()),
        remote_url: RequiredNullable::null(),
        worktree_root: RequiredNullable::value(
            workspace
                .worktree_root
                .clone()
                .unwrap_or_else(|| workspace.cwd.clone()),
        ),
        is_paseo_owned_worktree: workspace.is_paseo_owned_worktree
            && workspace.main_repo_root.is_some(),
        main_repo_root: RequiredNullable::from(workspace.main_repo_root.clone()),
    }
}

pub(crate) fn build_project_placement(
    workspace: &WorkspaceRecord,
    project: &ProjectRecord,
) -> ProjectPlacement {
    ProjectPlacement {
        // Upstream places the project *id* in this field; the persisted opaque
        // project key is not part of the placement payload.
        project_key: project.project_id.clone(),
        project_name: resolve_project_display_name(project),
        workspace_name: OptionalNullable::Value(resolve_workspace_display_name(workspace)),
        checkout: checkout_from_placement(workspace),
    }
}

fn metadata_to_wire(metadata: &paseo_core::registry::JsonObject) -> paseo_protocol::EntityMetadata {
    metadata
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Build the base descriptor exactly like upstream `describeWorkspaceRecord`:
/// no runtime git data, `status: done`, null `statusEnteredAt`, absent
/// `lastUserMessageAt`. Directory-listing entries then override
/// `statusEnteredAt`/`lastUserMessageAt` per the workspace-directory rules.
pub(crate) fn describe_workspace_record(
    workspace: &WorkspaceRecord,
    project: Option<&ProjectRecord>,
    setup_status: Option<String>,
    scripts: &super::scripts::Scripts,
) -> WorkspaceDescriptor {
    let worktree_slug = if workspace.is_paseo_owned_worktree {
        workspace
            .worktree_root
            .as_ref()
            .map(|root| last_path_segment(root))
    } else {
        None
    };
    let project_id = workspace.project_id.as_ref();
    let labels = workspace.labels.clone().filter(|labels| !labels.is_empty());
    WorkspaceDescriptor {
        parent_workspace_id: workspace.parent_workspace_id.clone(),
        id: workspace.workspace_id.clone(),
        project_id: project_id.cloned().into(),
        project_display_name: project
            .map(resolve_project_display_name)
            .or(project_id.cloned())
            .into(),
        project_custom_name: optional_nullable(project.and_then(|p| p.custom_name.clone())),
        project_custom_icon_revision: optional_nullable(
            project.and_then(|p| p.custom_icon_revision.clone()),
        ),
        project_root_path: project
            .map(|p| p.root_path.clone())
            .or(project_id.map(|_| workspace.cwd.clone()))
            .into(),
        workspace_directory: workspace.cwd.clone(),
        setup_status: optional_nullable(setup_status),
        worktree_slug,
        project_kind: project_id
            .map(|_| project.map_or(ProjectKind::NonGit, |p| map_project_kind(p.kind)))
            .into(),
        workspace_kind: map_workspace_kind(workspace.kind),
        name: resolve_workspace_display_name(workspace),
        title: optional_nullable(workspace.title.clone()),
        // Upstream `resolveOptionalWorkspaceDescriptorFields`: the persisted
        // branch and base branch (live git data is not projected yet).
        branch: optional_nullable(workspace.branch.clone()),
        base_branch: optional_nullable(workspace.base_branch.clone()),
        pinned_at: optional_nullable(workspace.pinned_at.clone()),
        labels,
        metadata: Some(metadata_to_wire(&workspace.metadata)),
        internal: None,
        background: Some(workspace.background),
        archiving_at: None,
        status: WorkspaceStatus::Done,
        waiting_on: Some(0),
        heartbeat_count: Some(0),
        status_entered_at: None,
        activity_at: RequiredNullable::null(),
        created_at: Some(workspace.created_at.clone()),
        updated_at: Some(workspace.updated_at.clone()).filter(|value| !value.is_empty()),
        last_user_message_at: OptionalNullable::Missing,
        diff_stat: OptionalNullable::Null,
        scripts: scripts.snapshot(workspace),
        git_runtime: OptionalNullable::Missing,
        github_runtime: OptionalNullable::Missing,
        forge: None,
        forge_web: None,
        project: project.map(|record| build_project_placement(workspace, record)),
        sync_seq: None,
    }
}

/// Upstream `projectWorkspaceDescriptorRecord` with a live git snapshot,
/// applied to a descriptor built from the persisted record: non-directory
/// workspaces take the live branch (falling back to the stored one), a
/// branch-derived name unless titled, the diff stat, and the git and forge
/// runtimes.
pub(crate) fn apply_git_snapshot(
    descriptor: &mut WorkspaceDescriptor,
    snapshot: &WorkspaceGitSnapshot,
) {
    if descriptor.workspace_kind == WorkspaceKind::Directory {
        return;
    }
    let live_branch = snapshot.current_branch().map(str::to_owned);
    if let Some(branch) = &live_branch {
        descriptor.branch = OptionalNullable::Value(branch.clone());
    }
    if descriptor.title.as_value().is_none() {
        descriptor.name =
            derive_workspace_display_name(&descriptor.workspace_directory, live_branch.as_deref());
    }
    descriptor.diff_stat = optional_nullable(snapshot.diff_stat());
    descriptor.git_runtime = match snapshot.git_runtime() {
        Some(runtime) => OptionalNullable::Value(runtime),
        None => OptionalNullable::Missing,
    };
    descriptor.github_runtime = OptionalNullable::Value(snapshot.github_runtime());
    descriptor.forge = snapshot.forge_id();
    descriptor.forge_web = snapshot.forge_web();
}

/// Wire sort keys use the upstream workspace state bucket priorities.
pub(crate) fn status_priority(status: WorkspaceStatus) -> u64 {
    match status {
        WorkspaceStatus::NeedsInput => 0,
        WorkspaceStatus::Failed => 1,
        WorkspaceStatus::Running => 2,
        WorkspaceStatus::Waiting => 3,
        WorkspaceStatus::Attention => 4,
        WorkspaceStatus::Done => 5,
    }
}
