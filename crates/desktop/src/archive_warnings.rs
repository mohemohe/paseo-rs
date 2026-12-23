//! What an archive would lose, in the user's words. The host checks it before the archive.

use std::collections::BTreeMap;

use paseo_protocol::WorkspaceArchiveWarning;

use crate::i18n::{Lang, tr, trf};

/// The warnings of each inspected workspace, by its ID.
pub type ArchiveWarnings = BTreeMap<String, Vec<WorkspaceArchiveWarning>>;

/// Picks the singular or the plural text. Both take the count as `{0}`.
fn counted(lang: Lang, count: u64, one: &'static str, many: &'static str) -> String {
    trf(
        lang,
        if count == 1 { one } else { many },
        &[&count.to_string()],
    )
}

pub(crate) fn line_changes(lang: Lang, additions: u64, deletions: u64) -> String {
    [
        (additions, "1行追加", "{0}行追加"),
        (deletions, "1行削除", "{0}行削除"),
    ]
    .into_iter()
    .filter(|(count, ..)| *count > 0)
    .map(|(count, one, many)| counted(lang, count, one, many))
    .collect::<Vec<_>>()
    .join(", ")
}

/// Localizes the warnings this app knows. Others show the host's own message.
pub(crate) fn describe(lang: Lang, warning: &WorkspaceArchiveWarning) -> String {
    if let Some(plugin) = &warning.plugin {
        return format!("{}: {}", plugin.name, warning.message);
    }
    let param = |name: &str| warning.params.as_ref()?.get(name)?.as_u64();
    let known = match warning.code.as_deref() {
        Some("agents.running") => param("count").map(|count| {
            counted(
                lang,
                count,
                "実行中のエージェント1件が停止されます（取り消しても停止したターンは再開されません）",
                "実行中のエージェント{0}件が停止されます（取り消しても停止したターンは再開されません）",
            )
        }),
        Some("worktree.uncommitted_changes") => param("files").map(|files| {
            let reason = counted(
                lang,
                files,
                "未コミットのファイル1件が完全に削除されます",
                "未コミットのファイル{0}件が完全に削除されます",
            );
            let lines = line_changes(
                lang,
                param("additions").unwrap_or_default(),
                param("deletions").unwrap_or_default(),
            );
            if lines.is_empty() {
                reason
            } else {
                trf(lang, "{0}（{1}）", &[&reason, &lines])
            }
        }),
        Some("directory.not_empty") => param("entries").map(|entries| {
            counted(
                lang,
                entries,
                "フォルダ内の1項目が完全に削除されます",
                "フォルダ内の{0}項目が完全に削除されます",
            )
        }),
        Some("check_failed") => Some(trf(
            lang,
            "このワークスペースを確認できませんでした: {0}",
            &[&warning.message],
        )),
        _ => None,
    };
    known.unwrap_or_else(|| warning.message.clone())
}

/// One line for each workspace that has something to lose.
pub(crate) fn list<'a>(
    lang: Lang,
    workspaces: impl IntoIterator<Item = (&'a str, &'a [WorkspaceArchiveWarning])>,
) -> String {
    workspaces
        .into_iter()
        .filter(|(_, warnings)| !warnings.is_empty())
        .map(|(name, warnings)| {
            let reasons = warnings
                .iter()
                .map(|warning| describe(lang, warning))
                .collect::<Vec<_>>();
            trf(lang, "{0}：{1}", &[name, &reasons.join(", ")])
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The question before removing a project from a host that checks archives. Such a host also
/// removes the project's Paseo worktrees. `workspaces` is unknown when its list is incomplete.
pub(crate) fn project_removal(
    lang: Lang,
    name: &str,
    workspaces: Option<usize>,
    agents: usize,
    warnings: &str,
) -> String {
    if workspaces == Some(0) && agents == 0 {
        return if warnings.is_empty() {
            trf(
                lang,
                "\"{0}\"をサイドバーから削除しますか？\n\nディスク上のファイルは変更されません。",
                &[name],
            )
        } else {
            trf(lang, "\"{0}\"を削除しますか？\n\n{1}", &[name, warnings])
        };
    }
    let rows = match workspaces {
        Some(count) => counted(
            lang,
            count as u64,
            "1件のワークスペース",
            "{0}件のワークスペース",
        ),
        None => tr(lang, "そのワークスペース").to_owned(),
    };
    let message = if agents == 0 {
        trf(
            lang,
            "\"{0}\"を削除しますか？\n\n{1}をアーカイブし、ターミナルを閉じ、Paseo の worktree を削除します。プロジェクトフォルダは変更されません。",
            &[name, &rows],
        )
    } else {
        let agents = counted(
            lang,
            agents as u64,
            "1件のエージェント",
            "{0}件のエージェント",
        );
        trf(
            lang,
            "\"{0}\"を削除しますか？\n\n{1}と{2}をアーカイブし、ターミナルを閉じ、Paseo の worktree を削除します。プロジェクトフォルダは変更されません。",
            &[name, &rows, &agents],
        )
    };
    if warnings.is_empty() {
        message
    } else {
        format!("{message}\n\n{warnings}")
    }
}

/// Fallback text for a warning-only refusal that can no longer be asked about.
pub(crate) fn summary(lang: Lang, warnings: &[WorkspaceArchiveWarning]) -> String {
    match warnings.first() {
        Some(first) => describe(lang, first),
        None => tr(lang, "ワークスペースのアーカイブに失敗しました").to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn warning(value: serde_json::Value) -> WorkspaceArchiveWarning {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn known_warnings_are_localized_and_others_keep_the_host_message() {
        for (value, ja, en) in [
            (
                json!({"message":"m","code":"agents.running","params":{"count":1}}),
                "実行中のエージェント1件が停止されます（取り消しても停止したターンは再開されません）",
                "1 running agent will be stopped (Undo cannot resume a stopped turn)",
            ),
            (
                json!({"message":"m","code":"worktree.uncommitted_changes","params":{"files":2,"additions":1,"deletions":3}}),
                "未コミットのファイル2件が完全に削除されます（1行追加, 3行削除）",
                "2 uncommitted files will be permanently deleted (1 added line, 3 deleted lines)",
            ),
            (
                json!({"message":"timed out","code":"check_failed"}),
                "このワークスペースを確認できませんでした: timed out",
                "Couldn't check this workspace: timed out",
            ),
            (
                json!({"message":"Paid server","code":"agents.running","plugin":{"id":"p","name":"Billing"}}),
                "Billing: Paid server",
                "Billing: Paid server",
            ),
            (
                json!({"message":"Something new","code":"future.check"}),
                "Something new",
                "Something new",
            ),
            // A known code without its count still says something.
            (
                json!({"message":"Agents run","code":"agents.running"}),
                "Agents run",
                "Agents run",
            ),
        ] {
            let warning = warning(value);
            assert_eq!(describe(Lang::Ja, &warning), ja);
            assert_eq!(describe(Lang::En, &warning), en);
        }
    }

    #[test]
    fn a_project_removal_names_what_it_archives() {
        assert_eq!(
            project_removal(Lang::En, "app", Some(2), 1, "main: Paid server"),
            "Remove \"app\"?\n\nThis will archive 2 workspaces and 1 agent, close terminals, and remove Paseo worktrees. Your project folder will not be changed.\n\nmain: Paid server"
        );
        assert_eq!(
            project_removal(Lang::En, "app", Some(0), 0, ""),
            "Remove \"app\"?\n\nThis will remove the project from Paseo. Files on disk will not be changed."
        );
    }
}
