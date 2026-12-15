use super::{KeyedLocks, SessionContext, WorkspaceService, normalize_lexically};
use paseo_core::{
    bounded_command::run_bounded_capturing_output,
    paseo_config::{MAX_PASEO_CONFIG_BYTES, lifecycle_commands, validate_for_edit},
    registry::ProjectRegistry,
    write_file_atomic,
};
use paseo_protocol::{
    ProjectConfigError as Error, ProjectConfigResult, ProjectConfigRevision as Revision,
    ReadProjectConfigRequestPayload, ReadProjectConfigResponsePayload, RequiredNullable,
    SessionOutboundMessage, WireBool, WriteProjectConfigRequestPayload,
    WriteProjectConfigResponsePayload,
};
use serde_json::{Number, Value};
use std::{
    fs, io,
    path::Path,
    process::Command,
    sync::LazyLock,
    time::{Duration, UNIX_EPOCH},
};

static EDIT_LOCKS: LazyLock<KeyedLocks> = LazyLock::new(KeyedLocks::default);

fn known_root(projects: ProjectRegistry, requested: &str) -> Option<String> {
    let root = normalize_lexically(&std::path::absolute(requested).ok()?);
    let projects = projects.list_active().ok()?;
    let known = |root: &str| {
        projects
            .iter()
            .any(|p| normalize_lexically(Path::new(&p.root_path)) == root)
    };
    if known(&root) {
        return Some(root);
    }
    let alias = fs::canonicalize(root)
        .ok()?
        .into_os_string()
        .into_string()
        .ok()?;
    known(&alias).then_some(alias)
}

fn revision(path: &Path) -> io::Result<Option<Revision>> {
    let stat = match fs::metadata(path) {
        Ok(stat) => stat,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !stat.is_file() || stat.len() > MAX_PASEO_CONFIG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid paseo.json file",
        ));
    }
    let modified = stat
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    let ms = modified.as_secs() as f64 * 1000.0 + modified.subsec_nanos() as f64 / 1_000_000.0;
    Ok(Some(Revision {
        mtime_ms: Number::from_f64(ms).expect("finite timestamp"),
        size: stat.len().into(),
    }))
}

fn same_revision(actual: Option<&Revision>, expected: Option<&Revision>) -> bool {
    match (actual, expected) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a.mtime_ms.as_f64() == b.mtime_ms.as_f64() && a.size.as_f64() == b.size.as_f64()
        }
        _ => false,
    }
}

fn setup_changes(root: &Path, current: Option<&Value>) -> Option<bool> {
    let result = run_bounded_capturing_output(
        Command::new("git")
            .current_dir(root)
            .env("LC_ALL", "C")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(["show", "HEAD:./paseo.json"]),
        None,
        Duration::from_secs(3),
    )
    .ok()?;
    let committed = if result.status.success() {
        let mut raw: Value = serde_json::from_slice(&result.stdout).ok()?;
        validate_for_edit(&mut raw).then(|| lifecycle_commands(&raw["worktree"]["setup"]))?
    } else {
        let error = String::from_utf8_lossy(&result.stderr);
        if !error.contains("does not exist in 'HEAD'")
            && !error.contains("exists on disk, but not in 'HEAD'")
        {
            return None;
        }
        Vec::new()
    };
    let local = current
        .map(|v| lifecycle_commands(&v["worktree"]["setup"]))
        .unwrap_or_default();
    Some(local != committed)
}

fn read_config(
    root: &Path,
) -> Result<ProjectConfigResult<RequiredNullable<Value>, RequiredNullable<Revision>>, Error> {
    let path = root.join("paseo.json");
    let revision = revision(&path).map_err(|_| Error::InvalidProjectConfig)?;
    let config = if revision.is_some() {
        let bytes = fs::read(path).map_err(|_| Error::InvalidProjectConfig)?;
        let mut raw = serde_json::from_slice(&bytes).map_err(|_| Error::InvalidProjectConfig)?;
        if !validate_for_edit(&mut raw) {
            return Err(Error::InvalidProjectConfig);
        }
        Some(raw)
    } else {
        None
    };
    Ok(ProjectConfigResult::Success {
        ok: WireBool,
        has_uncommitted_worktree_setup_changes: setup_changes(root, config.as_ref()),
        config: config.into(),
        revision: revision.into(),
    })
}

fn write_config(
    root: &Path,
    mut config: Value,
    expected: Option<&Revision>,
) -> Result<ProjectConfigResult<Value, Revision>, Error> {
    if !validate_for_edit(&mut config) {
        return Err(Error::InvalidProjectConfig);
    }
    let mut bytes = serde_json::to_vec_pretty(&config).map_err(|_| Error::InvalidProjectConfig)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_PASEO_CONFIG_BYTES {
        return Err(Error::InvalidProjectConfig);
    }
    let path = root.join("paseo.json");
    let current = revision(&path).map_err(|_| Error::WriteFailed)?;
    if !same_revision(current.as_ref(), expected) {
        return Err(Error::StaleProjectConfig {
            current_revision: current.into(),
        });
    }
    if !root.is_dir() {
        return Err(Error::WriteFailed);
    }
    write_file_atomic(&path, bytes).map_err(|_| Error::WriteFailed)?;
    let saved = revision(&path)
        .map_err(|_| Error::WriteFailed)?
        .ok_or(Error::WriteFailed)?;
    Ok(ProjectConfigResult::Success {
        ok: WireBool,
        has_uncommitted_worktree_setup_changes: setup_changes(root, Some(&config)),
        config,
        revision: saved,
    })
}

impl WorkspaceService {
    async fn project_config<C: Send + 'static, R: Send + 'static>(
        &self,
        requested: String,
        operation: impl FnOnce(&Path) -> Result<ProjectConfigResult<C, R>, Error> + Send + 'static,
    ) -> (String, ProjectConfigResult<C, R>) {
        let projects = self.inner.projects.clone();
        let path = requested.clone();
        let Ok(Some(root)) = tokio::task::spawn_blocking(move || known_root(projects, &path)).await
        else {
            return (
                requested,
                ProjectConfigResult::Failure {
                    ok: WireBool,
                    error: Error::ProjectNotFound,
                },
            );
        };
        let guard = EDIT_LOCKS.lock(root.clone()).await;
        let path = root.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            operation(Path::new(&path))
        })
        .await
        .unwrap_or(Err(Error::WriteFailed))
        .unwrap_or_else(|error| ProjectConfigResult::Failure {
            ok: WireBool,
            error,
        });
        (root, result)
    }

    pub(crate) async fn handle_read_project_config(
        &self,
        ctx: &SessionContext,
        request: ReadProjectConfigRequestPayload,
    ) {
        let (repo_root, result) = self.project_config(request.repo_root, read_config).await;
        ctx.send_session(SessionOutboundMessage::ReadProjectConfigResponse {
            payload: Box::new(ReadProjectConfigResponsePayload {
                request_id: request.request_id,
                repo_root,
                result,
            }),
        })
        .await;
    }

    pub(crate) async fn handle_write_project_config(
        &self,
        ctx: &SessionContext,
        request: WriteProjectConfigRequestPayload,
    ) {
        let (repo_root, result) = self
            .project_config(request.repo_root, move |root| {
                write_config(root, request.config, request.expected_revision.as_option())
            })
            .await;
        ctx.send_session(SessionOutboundMessage::WriteProjectConfigResponse {
            payload: Box::new(WriteProjectConfigResponsePayload {
                request_id: request.request_id,
                repo_root,
                result,
            }),
        })
        .await;
    }
}
