use std::path::Path;

use super::{CreateError, SessionContext, WorkspaceService, broadcast_created, runtime, worktree};
use crate::router::iso8601_utc_from_unix_ms;
use crate::services::plugin::caller;
use paseo_core::paths::{get_realpath_aware_relative_path, normalize_path_for_identity};
use paseo_core::workspace_provisioning::{
    GitClient, SystemProcessRunner, expand_tilde, has_paseo_worktree_metadata,
    resolve_paseo_worktrees_base_root,
};
use paseo_protocol::{
    CheckoutError, CheckoutErrorCode, CreatePaseoWorktreeRequestPayload,
    CreatePaseoWorktreeResponsePayload, OptionalNullable, PaseoWorktree,
    PaseoWorktreeArchiveRequestPayload, PaseoWorktreeArchiveResponsePayload,
    PaseoWorktreeListRequestPayload, PaseoWorktreeListResponsePayload, SessionOutboundMessage,
    WorkspaceDescriptor,
};

fn unknown(error: impl ToString) -> CheckoutError {
    CheckoutError {
        code: CheckoutErrorCode::Unknown,
        message: error.to_string(),
    }
}

fn created_at(path: &Path) -> String {
    let ms = std::fs::metadata(path).map_or(0, |stats| {
        if let Some(birth) = stats
            .created()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .filter(|duration| !duration.is_zero())
        {
            return birth.as_millis() as i64;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            stats.ctime() * 1000 + stats.ctime_nsec() / 1_000_000
        }
        #[cfg(not(unix))]
        {
            0
        }
    });
    iso8601_utc_from_unix_ms(ms)
}

pub(super) fn list_worktrees(home: &Path, cwd: &str) -> Result<Vec<PaseoWorktree>, CheckoutError> {
    if cwd.is_empty() {
        return Err(unknown("cwd or repoRoot is required"));
    }
    let expanded = expand_tilde(cwd);
    let cwd = Path::new(&expanded);
    let listing =
        worktree::git_stdout(cwd, &["worktree", "list", "--porcelain", "-z"]).map_err(|error| {
            if worktree::git_stdout(cwd, &["rev-parse", "--git-dir"]).is_err() {
                CheckoutError {
                    code: CheckoutErrorCode::NotGitRepo,
                    message: format!("Not a git repository: {expanded}"),
                }
            } else {
                unknown(error)
            }
        })?;
    let git = GitClient {
        runner: SystemProcessRunner,
    };
    let root =
        resolve_paseo_worktrees_base_root(home, crate::services::worktrees_root(home).as_deref())
            .join(git.worktree_project_hash(cwd));
    let mut entries = Vec::new();
    // Git lists the main checkout first. NUL separators preserve unusual path names.
    for record in listing.split("\0\0").skip(1) {
        let mut fields = record.split('\0');
        let Some(raw) = fields
            .next()
            .and_then(|line| line.strip_prefix("worktree "))
        else {
            continue;
        };
        let path = normalize_path_for_identity(raw);
        if get_realpath_aware_relative_path(&root.to_string_lossy(), &path).is_none()
            && !has_paseo_worktree_metadata(Path::new(&path))
        {
            continue;
        }
        let mut entry = PaseoWorktree {
            created_at: created_at(Path::new(&path)),
            worktree_path: path,
            head: OptionalNullable::Null,
            branch_name: OptionalNullable::Null,
        };
        for field in fields {
            if let Some(branch) = field.strip_prefix("branch refs/heads/") {
                entry.branch_name = OptionalNullable::Value(branch.to_owned());
            } else if let Some(head) = field.strip_prefix("HEAD ") {
                entry.head = OptionalNullable::Value(head.to_owned());
            }
        }
        entries.push(entry);
    }
    Ok(entries)
}

impl WorkspaceService {
    pub(crate) async fn handle_paseo_worktree_list(
        &self,
        ctx: &SessionContext,
        request: PaseoWorktreeListRequestPayload,
    ) {
        let home = self.inner.paseo_home.clone();
        let cwd = request.repo_root.or(request.cwd).unwrap_or_default();
        let result = caller::spawn_blocking(move || list_worktrees(&home, &cwd))
            .await
            .unwrap_or_else(|error| Err(unknown(error)));
        let (worktrees, error) = match result {
            Ok(entries) => (entries, None),
            Err(error) => (Vec::new(), Some(error)),
        };
        ctx.send_session(SessionOutboundMessage::PaseoWorktreeListResponse {
            payload: Box::new(PaseoWorktreeListResponsePayload {
                request_id: request.request_id,
                worktrees,
                error: error.into(),
            }),
        })
        .await;
    }

    async fn create_paseo_worktree(
        &self,
        request: CreatePaseoWorktreeRequestPayload,
        change_request: Option<worktree::ChangeRequest>,
    ) -> Result<
        (
            WorkspaceDescriptor,
            Option<String>,
            tokio::sync::OwnedMutexGuard<()>,
        ),
        CreateError,
    > {
        let inner = self.inner.clone();
        let (mut descriptor, reason, publication) = caller::spawn_blocking(move || {
            let (provisioned, publication) = worktree::provision_worktree_workspace(
                &inner,
                &worktree::WorktreeRequest {
                    cwd: Some(request.cwd),
                    project_id: request.project_id,
                    worktree_slug: request.worktree_slug,
                    action: request.action,
                    ref_name: request.ref_name.map(String::from),
                    change_request,
                    workspace_id: super::generate_workspace_id(),
                    base_branch: None,
                    branch_name: None,
                    title: None,
                    metadata: None,
                    background: false,
                    parent_workspace_id: None,
                },
                None,
            )?;
            Ok::<_, CreateError>((
                inner.describe_active(
                    &provisioned.workspace,
                    Some(&provisioned.project),
                    &super::WorkspaceActivity::default(),
                ),
                super::setup::skipped_reason(&provisioned.workspace),
                publication,
            ))
        })
        .await
        .map_err(|error| CreateError::internal(error.to_string()))??;
        runtime::apply_cached_git(&self.inner.git, &mut descriptor);
        Ok((descriptor, reason, publication))
    }

    pub(crate) async fn handle_create_paseo_worktree(
        &self,
        ctx: &SessionContext,
        request: CreatePaseoWorktreeRequestPayload,
    ) {
        let pr = worktree::prepare_pr(
            &self.inner,
            worktree::ChangeRequest::from_source(
                &self.inner.git,
                request.checkout_source.as_ref(),
                request.github_pr_number.map(|n| n.0),
            ),
            Some(request.cwd.clone()),
            request.project_id.clone(),
            request.ref_name.clone().map(String::from),
            None,
        )
        .await;
        let request_id = request.request_id.clone();
        let context = request.first_agent_context.clone().unwrap_or_else(|| {
            paseo_protocol::FirstAgentContext {
                prompt: request.name_context.clone(),
                attachments: request.attachments.clone(),
            }
        });
        let (workspace, setup_skipped_reason, error, error_code, publication) = match self
            .create_paseo_worktree(request, pr)
            .await
        {
            Ok((workspace, reason, guard)) => (Some(workspace), reason, None, None, Some(guard)),
            Err(error) => (None, None, Some(error.message), error.code, None),
        };
        ctx.send_session(SessionOutboundMessage::CreatePaseoWorktreeResponse {
            payload: Box::new(CreatePaseoWorktreeResponsePayload {
                request_id,
                workspace: workspace.clone().into(),
                error_code,
                setup_terminal_id: None.into(),
                setup_skipped_reason,
                error: error.into(),
            }),
        })
        .await;
        if let Some(descriptor) = workspace {
            broadcast_created(&self.inner, ctx, &descriptor).await;
            drop(publication);
            let selection = match &self.agents {
                Some(agents) => {
                    agents
                        .focused_generation_selection(ctx, &descriptor.workspace_directory)
                        .await
                }
                None => None,
            };
            self.update_publisher()
                .schedule_naming(
                    &descriptor.id,
                    super::naming::Seed::context(&context),
                    true,
                    selection,
                )
                .await;
            self.update_publisher()
                .schedule_worktree_setup(&descriptor.id)
                .await;
        }
    }

    pub(crate) async fn handle_paseo_worktree_archive(
        &self,
        ctx: &SessionContext,
        request: PaseoWorktreeArchiveRequestPayload,
    ) {
        let payload = match &self.agents {
            Some(agents) => self.archive_paseo(ctx, agents.clone(), request).await,
            None => PaseoWorktreeArchiveResponsePayload {
                request_id: request.request_id,
                success: false,
                removed_agents: Some(vec![]),
                removed_directory: None,
                directory_left_behind: None,
                warnings: None,
                error: Some(unknown("Agent service unavailable")).into(),
            },
        };
        ctx.send_session(SessionOutboundMessage::PaseoWorktreeArchiveResponse {
            payload: Box::new(payload),
        })
        .await;
    }
}
