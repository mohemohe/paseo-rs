//! What an archive would lose, asked before anything changes (upstream `workspace-archive`).
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use futures_util::future::join_all;
use paseo_core::registry::WorkspaceRecord;
use paseo_protocol::{RequiredNullable, WorkspaceArchiveInspection, WorkspaceArchiveWarning};
use serde_json::json;

use super::{WorkspaceService, backing};
use crate::services::agent::AgentService;
use crate::services::plugin::caller;

const MAX_COUNTED_FILES: usize = 500;
const MAX_COUNTED_BYTES: u64 = 512 * 1024;

/// The checks an archive without `force` has to pass.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ArchiveChecks {
    All,
    /// For a client that cannot show warnings. Removal still refuses to delete changes.
    Plugins,
}

/// One line for a client that shows only an error.
pub(crate) fn summary(warnings: &[WorkspaceArchiveWarning]) -> String {
    let Some(first) = warnings.first() else {
        return "Workspace archive was blocked.".into();
    };
    let line = match &first.plugin {
        Some(plugin) => format!("{}: {}", plugin.name, first.message),
        None => first.message.clone(),
    };
    match warnings.len() - 1 {
        0 => line,
        1 => format!("{line} (+1 more warning)"),
        more => format!("{line} (+{more} more warnings)"),
    }
}

fn check_failed(message: impl ToString) -> WorkspaceArchiveWarning {
    WorkspaceArchiveWarning {
        message: message.to_string(),
        code: Some("check_failed".into()),
        ..Default::default()
    }
}

fn warning(code: &str, message: String, params: serde_json::Value) -> WorkspaceArchiveWarning {
    WorkspaceArchiveWarning {
        message,
        code: Some(code.into()),
        params: serde_json::from_value(params).ok(),
        plugin: None,
    }
}

impl WorkspaceService {
    /// Warnings about archiving `records` together with the workspaces in `removing`.
    pub(super) async fn archive_warnings(
        &self,
        agents: &AgentService,
        records: &[WorkspaceRecord],
        removing: &[String],
        checks: ArchiveChecks,
        actor: Option<&str>,
    ) -> Vec<WorkspaceArchiveWarning> {
        let active: Vec<_> = records
            .iter()
            .filter(|record| record.archived_at.as_option().is_none())
            .collect();
        // Plugins may take seconds, so running agents are counted after them.
        let plugins = agents.plugins();
        let from_plugins = join_all(active.iter().map(|record| {
            let plugins = plugins.clone();
            async move {
                match plugins {
                    Some(plugins) => plugins.check_workspace_archive(record).await,
                    None => Vec::new(),
                }
            }
        }))
        .await;
        let mut warnings = Vec::new();
        if checks == ArchiveChecks::All {
            let ids: HashSet<_> = active.iter().map(|r| r.workspace_id.clone()).collect();
            let actor = actor.map(str::to_owned);
            let (inner, records, removing) =
                (self.inner.clone(), records.to_vec(), removing.to_vec());
            warnings = caller::spawn_blocking(move || {
                let mut warnings = running_agents(&inner.agents, &ids, actor.as_deref())
                    .unwrap_or_else(|error| vec![check_failed(error)]);
                let mut checked = HashSet::new();
                for record in &records {
                    match backing::managed_root(
                        &inner.paseo_home,
                        &inner.workspaces,
                        record,
                        &removing,
                    ) {
                        Ok(Some(root)) => match directory_entries(root) {
                            Ok(warning) => warnings.extend(warning),
                            Err(error) => warnings.push(check_failed(error)),
                        },
                        Ok(None) => {}
                        Err(error) => warnings.push(check_failed(error)),
                    }
                    match backing::disposable_root(
                        &inner.paseo_home,
                        &inner.workspaces,
                        record,
                        &removing,
                    ) {
                        Ok(Some(root)) if checked.insert(root.clone()) => {
                            warnings.extend(uncommitted_changes(&root));
                        }
                        Ok(_) => {}
                        Err(error) => warnings.push(check_failed(error)),
                    }
                }
                warnings
            })
            .await
            .unwrap_or_else(|error| vec![check_failed(error)]);
        }
        warnings.extend(from_plugins.into_iter().flatten());
        warnings
    }

    /// What archiving all of `ids` would lose, for each of them.
    pub(crate) async fn inspect_archive(
        &self,
        agents: &AgentService,
        ids: &[String],
    ) -> Vec<WorkspaceArchiveInspection> {
        join_all(ids.iter().map(|id| async move {
            self.inner.archives.wait_for_recovery(id).await;
            let (warnings, error) = match self.record(id, true).await {
                Err(error) => (Vec::new(), Some(error)),
                Ok(record) if record.archived_at.as_option().is_some() => {
                    (Vec::new(), Some("Workspace is already archived".to_owned()))
                }
                Ok(record) => (
                    self.archive_warnings(agents, &[record], ids, ArchiveChecks::All, None)
                        .await,
                    None,
                ),
            };
            WorkspaceArchiveInspection {
                workspace_id: id.clone(),
                warnings,
                error: RequiredNullable(error),
            }
        }))
        .await
    }
}

fn running_agents(
    storage: &paseo_core::agent_storage::AgentStorage,
    workspaces: &HashSet<String>,
    actor: Option<&str>,
) -> io::Result<Vec<WorkspaceArchiveWarning>> {
    let count = storage
        .list_active()?
        .iter()
        .filter(|agent| {
            agent.internal != Some(true)
                && agent.last_status == paseo_core::agent_storage::AgentStatus::Running
                && Some(agent.id.as_str()) != actor
                && agent
                    .workspace_id
                    .as_ref()
                    .is_some_and(|id| workspaces.contains(id))
        })
        .count();
    let message = match count {
        0 => return Ok(Vec::new()),
        1 => "1 agent is still running and will be stopped.".to_owned(),
        _ => format!("{count} agents are still running and will be stopped."),
    };
    Ok(vec![warning(
        "agents.running",
        message,
        json!({"count": count}),
    )])
}

/// Upstream `ManagedDirectoryBacking.inspectDisposal`.
fn directory_entries(root: &Path) -> io::Result<Option<WorkspaceArchiveWarning>> {
    let entries = match std::fs::read_dir(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        entries => entries?.count(),
    };
    let items = match entries {
        0 => return Ok(None),
        1 => "1 item".to_owned(),
        _ => format!("{entries} items"),
    };
    Ok(Some(warning(
        "directory.not_empty",
        format!("This workspace's folder contains {items} that will be permanently deleted."),
        json!({"entries": entries}),
    )))
}

/// Upstream `inspectWorktreeUncommittedChanges`.
fn uncommitted_changes(root: &Path) -> Option<WorkspaceArchiveWarning> {
    let Ok(status) = backing::git(
        root,
        &[
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    ) else {
        return Some(check_failed(
            "Git could not check the worktree for uncommitted changes.",
        ));
    };
    let (files, untracked) = changed_files(&status);
    let message = match files {
        0 => return None,
        1 => "1 file has uncommitted changes that will be deleted.".to_owned(),
        _ => format!("{files} files have uncommitted changes that will be deleted."),
    };
    let (additions, deletions) = tracked_lines(root);
    let additions = additions
        + untracked
            .iter()
            .take(MAX_COUNTED_FILES)
            .filter_map(|path| count_lines(&root.join(path)))
            .sum::<u64>();
    Some(warning(
        "worktree.uncommitted_changes",
        message,
        json!({"files": files, "additions": additions, "deletions": deletions}),
    ))
}

/// The number of changed files, and the untracked ones among them.
fn changed_files(status: &str) -> (usize, Vec<PathBuf>) {
    let mut files = 0;
    let mut untracked = Vec::new();
    let mut entries = status.split('\0');
    while let Some(entry) = entries.next() {
        let (Some(state), Some(path)) = (entry.get(..2), entry.get(3..)) else {
            continue;
        };
        files += 1;
        if state == "??" {
            untracked.push(path.into());
        }
        if state.contains(['R', 'C']) {
            // The original path of a rename or copy.
            entries.next();
        }
    }
    (files, untracked)
}

fn tracked_lines(root: &Path) -> (u64, u64) {
    let read = |args: &[&str]| backing::git(root, args).map(|stat| shortstat(&stat));
    read(&["diff", "--shortstat", "HEAD"]).unwrap_or_else(|_| {
        // There is no commit yet.
        let staged = read(&["diff", "--cached", "--shortstat"]).unwrap_or_default();
        let unstaged = read(&["diff", "--shortstat"]).unwrap_or_default();
        (staged.0 + unstaged.0, staged.1 + unstaged.1)
    })
}

fn shortstat(stat: &str) -> (u64, u64) {
    let count = |word: &str| {
        stat.split(',')
            .find(|part| part.contains(word))
            .and_then(|part| part.split_whitespace().next()?.parse().ok())
            .unwrap_or_default()
    };
    (count("insertion"), count("deletion"))
}

fn count_lines(path: &Path) -> Option<u64> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_COUNTED_BYTES {
        return None;
    }
    let content = fs::read(path).ok()?;
    if content.contains(&0) {
        return None;
    }
    let breaks = content.iter().filter(|byte| **byte == b'\n').count() as u64;
    Some(breaks + u64::from(!content.ends_with(b"\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncommitted_changes_count_files_and_lines() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        let git = |args: &[&str]| backing::git(root, args).unwrap();
        git(&["init", "-b", "main"]);
        fs::write(root.join("kept"), "a\nb\nc\n").unwrap();
        fs::write(root.join("moved"), "one\ntwo\nthree\nfour\n").unwrap();
        // Before the first commit there is no HEAD to compare with.
        git(&["add", "kept"]);
        let params = |root| uncommitted_changes(root).unwrap().params.unwrap();
        assert_eq!(params(root)["files"], 2);
        assert_eq!(params(root)["additions"], 7);
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-m",
            "first",
        ]);
        assert_eq!(uncommitted_changes(root), None);

        fs::write(root.join("kept"), "a\nB\nc\n").unwrap();
        git(&["mv", "moved", "renamed"]);
        fs::write(root.join("new"), "x\ny").unwrap();
        fs::write(root.join("binary"), [0, 10, 10]).unwrap();
        let warning = uncommitted_changes(root).unwrap();
        assert_eq!(
            warning.message,
            "4 files have uncommitted changes that will be deleted."
        );
        let params = json!(warning.params);
        assert_eq!(params, json!({"files": 4, "additions": 3, "deletions": 1}));
    }

    #[test]
    fn a_summary_names_the_plugin_and_counts_the_rest() {
        let mut first = check_failed("Paid server");
        assert_eq!(summary(&[first.clone()]), "Paid server");
        first.plugin = Some(paseo_protocol::WorkspaceArchiveWarningPlugin {
            id: "cloud".into(),
            name: "Cloud".into(),
        });
        let other = check_failed("x");
        assert_eq!(
            summary(&[first.clone(), other.clone()]),
            "Cloud: Paid server (+1 more warning)"
        );
        assert_eq!(
            summary(&[first, other.clone(), other]),
            "Cloud: Paid server (+2 more warnings)"
        );
    }
}
