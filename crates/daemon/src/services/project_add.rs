use super::{AgentService, SessionContext, WorkspaceService};
use super::{
    WorkspaceInheritance, WorkspaceServiceInner, broadcast_created,
    derive_project_key_for_checkout, iso8601_to_unix_ms, project_descriptor,
    provision_directory_workspace, publish_project, remote, resolve_directory_path, runtime,
};
use crate::router::{iso8601_utc_from_unix_ms, iso8601_utc_now, unix_time_ms};
use paseo_core::{
    paths::{are_equivalent_paths, last_path_segment, normalize_path_for_identity},
    registry::{ProjectAllocationInput, generate_workspace_id, get_or_create_active_project},
    workspace_provisioning::{
        GitClient, SystemProcessRunner, expand_tilde, project_kind_for_checkout,
    },
};
use paseo_protocol::{
    GhMissing, GithubRepository, ProjectGithubCloneProtocol, WorkspaceDescriptor,
    WorkspaceProjectDescriptor,
};
use paseo_protocol::{
    GithubSearchResult, OpenProjectRequestPayload, OpenProjectResponsePayload, OptionalNullable,
    ProjectAddRequestPayload, ProjectAddResponsePayload, ProjectCreateDirectoryRequestPayload,
    ProjectCreateDirectoryResponsePayload, ProjectGithubCloneRequestPayload,
    ProjectGithubCloneResponsePayload, ProjectProviderError, ProjectSuggestion,
    ProjectSuggestionsRequestPayload, ProjectSuggestionsResponsePayload, SessionOutboundMessage,
    WireBool, WorkspaceGithubSearchRepositoriesRequestPayload,
    WorkspaceGithubSearchRepositoriesResponsePayload,
};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::ErrorKind,
    path::Path,
    time::Duration,
};
use tokio::task::spawn_blocking;

impl WorkspaceService {
    async fn register_project(&self, cwd: String) -> Result<WorkspaceProjectDescriptor, String> {
        let _guard = self.inner.operation_lock.lock().await;
        let inner = self.inner.clone();
        let descriptor = spawn_blocking(move || {
            if paseo_core::managed_workspace::scope(&inner.paseo_home, &cwd).is_some() {
                return Err(std::io::Error::other(
                    "Cannot add a Paseo-managed workspace directory as a project",
                ));
            }
            let checkout = GitClient {
                runner: SystemProcessRunner,
            }
            .checkout(Path::new(&cwd))
            .ok();
            let server_id = paseo_core::get_pid_lock_info(&inner.paseo_home)
                .ok()
                .flatten()
                .and_then(|info| info.server_id)
                .flatten();
            let project = get_or_create_active_project(
                &inner.projects,
                ProjectAllocationInput {
                    project_key: derive_project_key_for_checkout(
                        &cwd,
                        checkout.as_ref(),
                        server_id.as_deref(),
                    ),
                    kind: project_kind_for_checkout(checkout.is_some()),
                    display_name: last_path_segment(&cwd),
                    root_path: cwd,
                    timestamp: iso8601_utc_now(),
                },
            )?;
            Ok::<_, std::io::Error>(project_descriptor(&inner.paseo_home, &project))
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        publish_project(
            &self.inner,
            &descriptor.project_id,
            Some(descriptor.clone()),
        )
        .await;
        Ok(descriptor)
    }

    async fn open_directory(
        &self,
        ctx: &SessionContext,
        cwd: String,
    ) -> Result<WorkspaceDescriptor, String> {
        let provisioning = self.inner.operation_lock.lock().await;
        let inner = self.inner.clone();
        let (id, recover) = spawn_blocking(move || {
            if let Some(workspace) = find_workspace_for_directory(&inner, &cwd)? {
                return Ok((
                    workspace.workspace_id,
                    workspace.archived_at.as_option().is_some(),
                ));
            }
            provision_directory_workspace(
                &inner,
                &cwd,
                None,
                None,
                None,
                WorkspaceInheritance {
                    inherit_worktree_project: false,
                    parent: None,
                    background: false,
                },
                &generate_workspace_id(),
            )
            .map(|(workspace, _)| (workspace.workspace_id, false))
            .map_err(|e| e.message)
        })
        .await
        .map_err(|e| e.to_string())??;
        if recover {
            self.recover(ctx.connection_id(), id.clone()).await?;
        }
        let mut descriptor = self
            .update_publisher()
            .describe(&id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("Workspace not found")?;
        runtime::warm_descriptor(&self.inner.git, &mut descriptor).await;
        drop(provisioning);
        // Recovery already published the workspace and its restored agents.
        if !recover {
            let _guard = self.inner.publication_lock.lock().await;
            broadcast_created(&self.inner, ctx, &descriptor).await;
        }
        Ok(descriptor)
    }

    pub(crate) async fn handle_open_project(
        &self,
        ctx: &SessionContext,
        request: OpenProjectRequestPayload,
    ) {
        let (workspace, error, error_code) = match existing_directory(&request.cwd).await {
            Ok(cwd) => match self.open_directory(ctx, cwd).await {
                Ok(workspace) => (Some(workspace), None, OptionalNullable::Missing),
                Err(e) => (None, Some(e), OptionalNullable::Missing),
            },
            Err(e) => (
                None,
                Some(e),
                OptionalNullable::Value("directory_not_found".into()),
            ),
        };
        ctx.send_session(SessionOutboundMessage::OpenProjectResponse {
            payload: Box::new(OpenProjectResponsePayload {
                request_id: request.request_id,
                workspace: workspace.into(),
                error: error.into(),
                error_code,
            }),
        })
        .await;
    }

    pub(crate) async fn handle_project_add(
        &self,
        ctx: &SessionContext,
        request: ProjectAddRequestPayload,
    ) {
        let (project, error, error_code) = match existing_directory(&request.cwd).await {
            Ok(cwd) => match self.register_project(cwd).await {
                Ok(project) => (Some(project), None, OptionalNullable::Missing),
                Err(e) => (None, Some(e), OptionalNullable::Missing),
            },
            Err(e) => (
                None,
                Some(e),
                OptionalNullable::Value("directory_not_found".into()),
            ),
        };
        ctx.send_session(SessionOutboundMessage::ProjectAddResponse {
            payload: Box::new(ProjectAddResponsePayload {
                request_id: request.request_id,
                project: project.into(),
                error: error.into(),
                error_code,
            }),
        })
        .await;
    }

    pub(crate) async fn handle_project_create_directory(
        &self,
        ctx: &SessionContext,
        request: ProjectCreateDirectoryRequestPayload,
    ) {
        let result =
            spawn_blocking(move || create_directory(request.parent_path.trim(), &request.name))
                .await
                .unwrap_or_else(|e| Err(("filesystem_error", e.to_string(), None)));
        let (path, project, error, code) = match result {
            Err((code, error, path)) => (path, None, Some(error), Some(code)),
            Ok(path) => match self.register_project(path.clone()).await {
                Ok(project) => (Some(path), Some(project), None, None),
                Err(error) => {
                    let rollback = path.clone();
                    let message = match spawn_blocking(move || fs::remove_dir(rollback)).await {
                        Ok(Ok(())) => format!("Failed to register project: {error}"),
                        Ok(Err(e)) => {
                            format!("Failed to register project and roll back directory: {e}")
                        }
                        Err(e) => e.to_string(),
                    };
                    (Some(path), None, Some(message), Some("registration_failed"))
                }
            },
        };
        ctx.send_session(SessionOutboundMessage::ProjectCreateDirectoryResponse {
            payload: Box::new(ProjectCreateDirectoryResponsePayload {
                request_id: request.request_id,
                directory_path: path.into(),
                project: project.into(),
                error: error.into(),
                error_code: code.map(str::to_owned).into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_project_suggestions(
        &self,
        ctx: &SessionContext,
        request: ProjectSuggestionsRequestPayload,
    ) {
        let since = match request.since.as_deref().filter(|s| !s.is_empty()) {
            Some(s) => match iso8601_to_unix_ms(s) {
                Some(t) => t,
                None => {
                    ctx.send_rpc_error(
                        request.request_id,
                        Some("project.suggestions.request".into()),
                        format!("Invalid since timestamp: {s}"),
                        Some("invalid_since".into()),
                    )
                    .await;
                    return;
                }
            },
            None => unix_time_ms() - 30 * 86400000,
        };
        let mut provider_errors = Vec::new();
        let mut history = Vec::new();
        if let Some(agents) = &self.agents
            && request
                .providers
                .as_ref()
                .is_none_or(|ids| ids.iter().any(|id| id == "claude"))
        {
            let scan = tokio::time::timeout(
                Duration::from_secs(45),
                agents.claude_history(SESSION_LIMIT),
            )
            .await;
            match scan.unwrap_or_else(|_| {
                Err(
                    "Timed out listing importable sessions for provider 'claude' after 45000ms"
                        .into(),
                )
            }) {
                Ok(entries) => history = entries,
                Err(message) => provider_errors.push(ProjectProviderError {
                    provider: "claude".into(),
                    message,
                }),
            }
        }
        let inner = self.inner.clone();
        let result = spawn_blocking(move || {
            suggestions(
                &inner,
                history,
                request.providers,
                since,
                request.limit.unwrap_or(20) as usize,
            )
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map_err(|e| e.to_string()));
        match result {
            Ok(suggestions) => {
                ctx.send_session(SessionOutboundMessage::ProjectSuggestionsResponse {
                    payload: Box::new(ProjectSuggestionsResponsePayload {
                        request_id: request.request_id,
                        suggestions,
                        provider_errors,
                    }),
                })
                .await
            }
            Err(e) => {
                ctx.send_rpc_error(
                    request.request_id,
                    Some("project.suggestions.request".into()),
                    e,
                    Some("project_suggestions_failed".into()),
                )
                .await
            }
        };
    }
}

/// Upstream findWorkspaceForDirectory selects the oldest public active workspace,
/// falling back to an archived one only if its project is still active.
pub(super) fn find_workspace_for_directory(
    inner: &WorkspaceServiceInner,
    cwd: &str,
) -> Result<Option<paseo_core::registry::WorkspaceRecord>, String> {
    let existing = inner
        .workspaces
        .list_all()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|w| !w.background && are_equivalent_paths(&w.cwd, cwd))
        .min_by_key(|w| {
            (
                w.archived_at.as_option().is_some(),
                iso8601_to_unix_ms(&w.created_at),
                w.workspace_id.clone(),
            )
        });
    if let Some(workspace) = &existing
        && workspace.archived_at.as_option().is_some()
        && workspace.project_id.is_some()
        && inner
            .projects
            .of_workspace(workspace)
            .map_err(|e| e.to_string())?
            .is_none_or(|project| project.archived_at.as_option().is_some())
    {
        return Ok(None);
    }
    Ok(existing)
}

async fn existing_directory(path: &str) -> Result<String, String> {
    let path = expand_tilde(path);
    spawn_blocking(move || {
        if Path::new(&path).is_dir() {
            Ok(resolve_directory_path(&path))
        } else {
            Err(format!("Directory not found: {path}"))
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

type DirectoryFailure = (&'static str, String, Option<String>);
fn create_directory(parent: &str, name: &str) -> Result<String, DirectoryFailure> {
    let invalid = if name.trim().is_empty() {
        Some("Directory name cannot be empty")
    } else if name.trim() != name {
        Some("Directory name cannot start or end with whitespace")
    } else if matches!(name, "." | "..") {
        Some("Directory name cannot be . or ..")
    } else if name.contains(['/', '\\', '\0']) {
        Some("Directory name must be a single name without path separators")
    } else if matches!(name.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z', b':', ..]) {
        Some("Directory name cannot be an absolute path")
    } else {
        None
    };
    if let Some(message) = invalid {
        return Err(("invalid_name", message.into(), None));
    }
    if parent.is_empty() {
        return Err((
            "parent_directory_not_found",
            "Parent directory is required".into(),
            None,
        ));
    }
    let parent = resolve_directory_path(parent);
    let missing = || {
        (
            "parent_directory_not_found",
            format!("Parent directory not found: {parent}"),
        )
    };
    match fs::metadata(&parent) {
        Ok(m) if m.is_dir() => {}
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            return Err((
                "permission_denied",
                format!("Permission denied reading parent directory: {parent}"),
                None,
            ));
        }
        Err(e) if !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Err((
                "filesystem_error",
                format!("Failed to inspect parent directory: {e}"),
                None,
            ));
        }
        _ => {
            let (code, message) = missing();
            return Err((code, message, None));
        }
    }
    let path = Path::new(&parent).join(name).to_string_lossy().into_owned();
    if let Err(e) = fs::create_dir(&path) {
        let (code, message) = match e.kind() {
            ErrorKind::AlreadyExists => (
                "directory_exists",
                format!("Directory already exists: {path}"),
            ),
            ErrorKind::NotFound | ErrorKind::NotADirectory => missing(),
            ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => (
                "permission_denied",
                format!("Permission denied creating directory: {path}"),
            ),
            _ => (
                "filesystem_error",
                format!("Failed to create directory: {e}"),
            ),
        };
        return Err((code, message, Some(path)));
    }
    Ok(path)
}

const SESSION_LIMIT: usize = 500;

struct SuggestionSession {
    time: i64,
    provider: String,
    cwd: String,
    metadata: bool,
}

fn suggestions(
    inner: &WorkspaceServiceInner,
    history: Vec<(paseo_agent::PersistedSession, i64)>,
    providers: Option<Vec<String>>,
    since: i64,
    limit: usize,
) -> std::io::Result<Vec<ProjectSuggestion>> {
    let mut excluded: HashSet<_> = inner
        .projects
        .list_active()?
        .into_iter()
        .map(|p| normalize_path_for_identity(&p.root_path))
        .collect();
    excluded.insert(normalize_path_for_identity(&expand_tilde("~")));
    let mut sessions = Vec::new();
    let mut by_id = HashMap::new();
    for (session, time) in history {
        let metadata = session
            .first_prompt_preview
            .as_deref()
            .is_some_and(|prompt| {
                let prompt = prompt.trim_start();
                prompt.starts_with(AgentService::METADATA_PROMPT)
                    || prompt
                        .starts_with("Generate a title and a git branch name for a coding agent")
            });
        // History arrives newest first. Keep its prompt classification even for imported agents.
        by_id
            .entry(("claude".to_owned(), session.session_id))
            .or_insert_with(|| SuggestionSession {
                time,
                provider: "claude".into(),
                cwd: session.cwd,
                metadata,
            });
    }
    for agent in inner.agents.list_all()? {
        if providers
            .as_ref()
            .is_some_and(|ids| !ids.contains(&agent.provider))
        {
            continue;
        }
        let Some(time) = iso8601_to_unix_ms(
            agent
                .last_activity_at
                .as_deref()
                .unwrap_or(&agent.updated_at),
        ) else {
            continue;
        };
        let session = SuggestionSession {
            time,
            provider: agent.provider,
            cwd: agent.cwd,
            metadata: false,
        };
        if let Some(handle) = agent.persistence.as_option() {
            by_id
                .entry((handle.provider.clone(), handle.session_id.clone()))
                .and_modify(|existing| existing.time = existing.time.max(time))
                .or_insert(session);
        } else {
            sessions.push(session);
        }
    }
    sessions.extend(by_id.into_values());
    sessions.sort_by_key(|session| std::cmp::Reverse(session.time));
    let mut roots = HashMap::new();
    let mut groups = HashMap::new();
    for session in sessions.into_iter().take(SESSION_LIMIT) {
        let time = session.time;
        if time < since || session.metadata || session.cwd.trim().is_empty() {
            continue;
        }
        let cwd = resolve_directory_path(&session.cwd);
        let Some(root) = roots.entry(cwd.clone()).or_insert_with(|| {
            if !Path::new(&cwd).is_dir() {
                return None;
            }
            let root = GitClient {
                runner: SystemProcessRunner,
            }
            .checkout(Path::new(&cwd))
            .map(|git| git.main_repo_root.unwrap_or(git.root_path))
            .unwrap_or(cwd);
            (Path::new(&root).parent().is_some() && Path::new(&root).is_dir()).then_some(root)
        }) else {
            continue;
        };
        let key = normalize_path_for_identity(root);
        if excluded.contains(&key) {
            continue;
        }
        let group = groups.entry(key).or_insert_with(|| ProjectSuggestion {
            root_path: root.clone(),
            display_name: last_path_segment(root),
            session_count: 0,
            provider_ids: vec![],
            last_activity_at: iso8601_utc_from_unix_ms(time),
        });
        group.session_count += 1;
        if !group.provider_ids.contains(&session.provider) {
            group.provider_ids.push(session.provider);
            group.provider_ids.sort();
        }
    }
    let mut results: Vec<_> = groups.into_values().collect();
    results.sort_by(|a, b| {
        b.last_activity_at
            .cmp(&a.last_activity_at)
            .then(a.root_path.cmp(&b.root_path))
    });
    results.truncate(limit);
    Ok(results)
}

impl WorkspaceService {
    pub(crate) async fn handle_workspace_github_search_repositories(
        &self,
        ctx: &SessionContext,
        request: WorkspaceGithubSearchRepositoriesRequestPayload,
    ) {
        let program = crate::transport::GH_PROGRAM.get();
        let cwd = self.inner.paseo_home.clone();
        let result = spawn_blocking(move || {
            search(
                &program,
                &cwd,
                request.query.trim(),
                request.limit.unwrap_or(20),
            )
        })
        .await
        .unwrap_or_else(|e| Err(search_error(e.to_string())));
        let (repositories, result) = match result {
            Ok(repos) => (
                repos,
                GithubSearchResult::Success {
                    available: WireBool,
                    error: (),
                },
            ),
            Err(error) => (vec![], error),
        };
        ctx.send_session(
            SessionOutboundMessage::WorkspaceGithubSearchRepositoriesResponse {
                payload: Box::new(WorkspaceGithubSearchRepositoriesResponsePayload {
                    request_id: request.request_id,
                    repositories,
                    result,
                }),
            },
        )
        .await;
    }

    pub(crate) async fn handle_project_github_clone(
        &self,
        ctx: &SessionContext,
        request: ProjectGithubCloneRequestPayload,
    ) {
        let mut repo = request.repo;
        let mut checkout_path = None;
        let result = async {
            let (display, url) = clone_source(&repo, request.clone_protocol)?;
            repo = display;
            let name = repo.rsplit('/').next().unwrap_or_default();
            let parent =
                std::path::PathBuf::from(resolve_directory_path(request.target_directory.as_str()));
            let checkout = parent.join(name);
            let path = checkout.to_string_lossy().into_owned();
            checkout_path = Some(path.clone());
            let program = crate::transport::GH_PROGRAM.get();
            spawn_blocking(move || clone_repository(&program, &parent, &checkout, &url))
                .await
                .map_err(|e| e.to_string())??;
            self.register_project(path).await
        }
        .await;
        let (project, error) = match result {
            Ok(p) => (Some(p), None),
            Err(e) => (None, Some(e)),
        };
        ctx.send_session(SessionOutboundMessage::ProjectGithubCloneResponse {
            payload: Box::new(ProjectGithubCloneResponsePayload {
                request_id: request.request_id,
                repo,
                checkout_path: checkout_path.into(),
                project: project.into(),
                error: error.into(),
            }),
        })
        .await;
    }
}

fn search_error(error: String) -> GithubSearchResult {
    GithubSearchResult::Error {
        available: WireBool,
        error,
    }
}

fn gh(
    program: &Path,
    cwd: &Path,
    args: &[&str],
    seconds: u64,
) -> Result<String, GithubSearchResult> {
    let output = crate::services::process::run_bounded(
        program,
        args,
        cwd,
        &[
            ("GH_PROMPT_DISABLED", "1"),
            ("GH_NO_UPDATE_NOTIFIER", "1"),
            ("NO_COLOR", "1"),
            ("GIT_TERMINAL_PROMPT", "0"),
        ],
        None,
        Duration::from_secs(seconds),
    )
    .map_err(|e| match e.kind() {
        ErrorKind::NotFound | ErrorKind::PermissionDenied => GithubSearchResult::Unavailable {
            available: WireBool,
            reason: GhMissing,
            error: "GitHub CLI (gh) is not installed or not in PATH".into(),
        },
        _ => search_error(e.to_string()),
    })?;
    if output.success {
        return Ok(output.stdout);
    }
    let message = output.stderr.trim();
    let lower = message.to_ascii_lowercase();
    if output.code == Some(4)
        || [
            "gh auth login",
            "not logged",
            "not authenticated",
            "http 401",
            "bad credentials",
        ]
        .iter()
        .any(|s| lower.contains(s))
    {
        return Err(GithubSearchResult::Unauthenticated {
            available: WireBool,
            error: "GitHub CLI is not authenticated. Run gh auth login on the host.".into(),
        });
    }
    Err(search_error(if message.is_empty() {
        format!("gh {} failed", args.join(" "))
    } else {
        message.into()
    }))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    id: serde_json::Value,
    name: String,
    #[serde(alias = "fullName")]
    name_with_owner: String,
    description: Option<String>,
    is_private: bool,
    updated_at: String,
    url: String,
    ssh_url: Option<String>,
}

fn search(
    program: &Path,
    cwd: &Path,
    query: &str,
    limit: u32,
) -> Result<Vec<GithubRepository>, GithubSearchResult> {
    let size = limit.to_string();
    let read = |args: &[&str]| {
        let data = gh(program, cwd, args, 30)?;
        serde_json::from_str::<Vec<Repository>>(if data.trim().is_empty() { "[]" } else { &data })
            .map_err(|e| search_error(e.to_string()))
    };
    let mut rows = if query.is_empty() {
        read(&[
            "repo",
            "list",
            "--json",
            "id,name,nameWithOwner,description,isPrivate,updatedAt,sshUrl,url",
            "--limit",
            &size,
        ])?
    } else {
        let args = [
            "search",
            "repos",
            query,
            "--json",
            "id,name,fullName,description,isPrivate,updatedAt,url",
            "--limit",
            &size,
        ];
        let mut all = read(&[&args[..], &["--sort", "updated", "--order", "desc"]].concat())?;
        all.sort_by_key(|r| !r.is_private);
        if !query.split_whitespace().any(|s| {
            matches!(
                s.trim_start_matches('-').to_ascii_lowercase().as_str(),
                "is:private" | "is:internal" | "is:public"
            )
        }) {
            let mut private = read(&[&args[..], &["--visibility=private"]].concat())?;
            private.extend(all);
            all = private;
        }
        all
    };
    let ssh = gh(
        program,
        cwd,
        &["config", "get", "git_protocol", "--host", "github.com"],
        10,
    )
    .is_ok_and(|s| s.trim().eq_ignore_ascii_case("ssh"));
    let mut seen = HashSet::new();
    rows.retain(|row| seen.insert(row.id.clone()));
    rows.into_iter()
        .take(limit as usize)
        .map(|row| {
            let id = match row.id {
                serde_json::Value::String(s) => s.trim().to_owned(),
                serde_json::Value::Number(n) => n.to_string(),
                _ => return Err(search_error("Invalid repository ID".into())),
            };
            let owner = row.name_with_owner.trim();
            if !owner.contains('/') || owner.len() < 3 {
                return Err(search_error(format!(
                    "GitHub repository is missing owner identity: {owner}"
                )));
            }
            let clone_url = if ssh {
                row.ssh_url
                    .unwrap_or_else(|| format!("git@github.com:{owner}.git"))
            } else {
                row.url
            };
            Ok(GithubRepository {
                id: paseo_protocol::NonEmptyString::new(id).map_err(search_error)?,
                name: paseo_protocol::NonEmptyString::new(row.name.trim()).map_err(search_error)?,
                name_with_owner: owner.into(),
                description: row.description.into(),
                visibility: if row.is_private {
                    paseo_protocol::GithubRepositoryVisibility::Private
                } else {
                    paseo_protocol::GithubRepositoryVisibility::Public
                },
                updated_at: row.updated_at,
                clone_url,
            })
        })
        .collect()
}

fn clone_source(
    repo: &str,
    protocol: Option<ProjectGithubCloneProtocol>,
) -> Result<(String, String), String> {
    let valid = |s: &str| {
        !matches!(s, "" | "." | "..")
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    };
    if let Some(remote) = remote::parse_git_remote_location(repo) {
        if repo.starts_with('-') || !remote.path.rsplit('/').next().is_some_and(valid) {
            return Err("Repository name contains invalid characters".into());
        }
        return Ok((remote.path, repo.into()));
    }
    let (owner, name) = repo
        .split_once('/')
        .ok_or("Repository must use owner/repo format or a git remote URL")?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    if !valid(owner) || !valid(name) {
        return Err("Repository contains invalid characters".into());
    }
    let display = format!("{owner}/{name}");
    let url = match protocol.ok_or("Clone protocol is required for owner/repo repository names")? {
        ProjectGithubCloneProtocol::Https => format!("https://github.com/{display}.git"),
        ProjectGithubCloneProtocol::Ssh => format!("git@github.com:{display}.git"),
    };
    Ok((display, url))
}

fn clone_repository(
    program: &Path,
    parent: &Path,
    checkout: &Path,
    url: &str,
) -> Result<(), String> {
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    match fs::symlink_metadata(checkout) {
        Ok(_) => {
            return Err(format!(
                "Checkout path already exists: {}",
                checkout.display()
            ));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    let staging = parent.join(format!(".paseo-clone-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&staging).map_err(|e| e.to_string())?;
    let target = staging.join("checkout");
    let result = gh(
        program,
        parent,
        &["repo", "clone", url, &target.to_string_lossy()],
        300,
    )
    .map_err(|e| match e {
        GithubSearchResult::Unavailable { error, .. }
        | GithubSearchResult::Unauthenticated { error, .. }
        | GithubSearchResult::Error { error, .. } => error,
        GithubSearchResult::Success { .. } => unreachable!(),
    })
    .and_then(|_| fs::rename(target, checkout).map_err(|e| e.to_string()));
    let _ = fs::remove_dir_all(staging);
    result
}
