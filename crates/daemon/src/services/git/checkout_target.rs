//! Resolve checkout metadata only. The worktree caller fetches the change request refs.
use super::{
    forge::{GhCli, GhError},
    snapshot::GitCli,
};
use crate::services::workspace::remote::parse_git_remote_location;
use paseo_core::workspace_provisioning::{ChangeRequestCheckoutTarget, CheckoutRef};
use serde_json::Value;

const QUERY: &str = "
query PullRequestCheckoutTarget($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      number
      baseRefName
      headRefName
      isCrossRepository
      headRepositoryOwner {
        login
      }
      headRepository {
        sshUrl
        url
      }
    }
  }
}";
const NO_REPO: &str = "Unable to resolve GitHub repository for pull request checkout";
const NO_PR: &str = "Pull request not found";

impl super::GitRuntimeService {
    // Runs on the creation worker alongside the other blocking Git commands.
    pub(crate) fn resolve_worktree_pr(
        &self,
        cwd: &std::path::Path,
        forge: Option<&str>,
        number: u64,
        supplied: Option<&str>,
    ) -> Result<ChangeRequestCheckoutTarget, String> {
        use super::forge::{ForgeTarget, forge_target};
        let remote = "origin";
        let url = GitCli::new(cwd)
            .stdout(&["remote", "get-url", remote])
            .unwrap_or_default();
        let inner = &self.inner;
        let target = inner.resolver.resolve(
            &url,
            forge_target(Some(&url)),
            &inner.gh_program,
            &inner.glab_program,
            &inner.tea_program,
            &inner.ssh_program,
            cwd,
        );
        let resolved = match &target {
            ForgeTarget::GitHub { .. } => Some("github"),
            ForgeTarget::GitLab { .. } => Some("gitlab"),
            ForgeTarget::Gitea { brand, .. } => Some(*brand),
            _ => None,
        };
        let forge = forge.filter(|v| !v.is_empty());
        if let (Some(source), Some(workspace)) = (forge, resolved)
            && source != workspace
        {
            return Err(format!(
                "Checkout source is for {source}, but this workspace resolved to {workspace}"
            ));
        }
        let forge = resolved.or(forge).unwrap_or("github");
        if matches!(forge, "gitea" | "forgejo" | "codeberg") {
            let location = parse_git_remote_location(&url).ok_or("Invalid Gitea origin")?;
            let host = match &target {
                ForgeTarget::Gitea { web_host, .. } => web_host,
                _ => &location.host,
            };
            return super::gitea::checkout_target(
                &inner.tea_program,
                cwd,
                forge,
                host,
                &url,
                number,
                supplied,
            );
        }
        if forge == "gitlab" {
            let location = parse_git_remote_location(&url)
                .ok_or("Unable to resolve GitLab repository for merge request checkout")?;
            let host = match &target {
                ForgeTarget::GitLab { web_host } => web_host.as_str(),
                _ => &location.host,
            };
            return super::gitlab::checkout_target(
                &inner.glab_program,
                cwd,
                host,
                remote,
                &location.path,
                number,
                supplied,
            );
        }
        if forge != "github" {
            return Err(format!(
                "Checkout from change request is not supported for {forge} yet"
            ));
        }
        let gh = GhCli {
            host: match &target {
                ForgeTarget::GitHub { web_host } => web_host,
                _ => "github.com",
            },
            program: &inner.gh_program,
            cwd,
        };
        resolve_github_change_request_checkout(&gh, number, supplied).map_err(|e| e.message())
    }
}

fn error(message: &str) -> GhError {
    GhError::Command {
        message: message.into(),
        stderr: String::new(),
    }
}

fn json(gh: &GhCli<'_>, args: &[&str], missing: &str) -> Result<Value, GhError> {
    let stdout = gh.run(args).map_err(|e| match e {
        GhError::Missing => error("GitHub CLI (gh) is not installed or not in PATH"),
        _ if e.is_auth_failure() => error("GitHub CLI authentication failed"),
        _ if args[0] == "repo" => error(NO_REPO),
        _ => e,
    })?;
    serde_json::from_str(&stdout).map_err(|_| error(missing))
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

pub(super) fn local_branch(head: &str, number: u64, owner: Option<&str>) -> String {
    let owner = owner.map(str::to_lowercase).filter(|s| {
        s.starts_with(|c: char| c.is_ascii_alphanumeric())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            && !s.contains("..")
            && !s.ends_with('.')
            && !s.ends_with(".lock")
    });
    let fallback = format!("pr-{number}");
    match owner {
        Some(login) => format!("{login}/{head}"),
        None if head == fallback => fallback,
        None => format!("{fallback}/{head}"),
    }
}

fn checkout_refs(git: &GitCli, repo: &str, number: u64) -> Vec<CheckoutRef> {
    let config = git
        .stdout(&["config", "--get-regexp", r"^remote\..+\.url$"])
        .unwrap_or_default();
    let mut names: Vec<_> = config
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let name = parts
                .next()?
                .strip_prefix("remote.")?
                .strip_suffix(".url")?;
            let remote = parse_git_remote_location(parts.next()?)?;
            remote.path.eq_ignore_ascii_case(repo).then_some(name)
        })
        .collect();
    if names.is_empty() {
        names.extend(["origin", "upstream"]);
    }
    names
        .into_iter()
        .map(|name| CheckoutRef {
            remote_name: Some(name.into()),
            remote_ref: format!("refs/pull/{number}/head"),
            expected_sha: None,
        })
        .collect()
}

pub(super) fn repository(owner: Option<&str>, url: Option<&str>) -> String {
    let Some(url) = url else {
        return owner.unwrap_or("unknown repository").into();
    };
    let mut parts = url
        .strip_suffix(".git")
        .unwrap_or(url)
        .rsplit(['/', ':'])
        .filter(|v| !v.is_empty());
    let name = parts.next().unwrap_or("unknown repository");
    match owner.or_else(|| parts.next()) {
        Some(login) => format!("{login}/{name}"),
        None => name.into(),
    }
}

/// The injected CLI carries the repository root in its cwd.
pub(crate) fn resolve_github_change_request_checkout(
    gh: &GhCli<'_>,
    number: u64,
    supplied: Option<&str>,
) -> Result<ChangeRequestCheckoutTarget, GhError> {
    let repo = json(
        gh,
        &[
            "repo",
            "view",
            "--json",
            "owner,name,parent,defaultBranchRef",
        ],
        NO_REPO,
    )?;
    let owner = text(&repo["owner"]["login"]).ok_or_else(|| error(NO_REPO))?;
    let name = text(&repo["name"]).ok_or_else(|| error(NO_REPO))?;
    let response = json(
        gh,
        &[
            "api",
            "graphql",
            "-f",
            &format!("query={QUERY}"),
            "-F",
            &format!("owner={owner}"),
            "-F",
            &format!("name={name}"),
            "-F",
            &format!("number={number}"),
        ],
        NO_PR,
    )?;
    let pr = &response["data"]["repository"]["pullRequest"];
    let cross = pr["isCrossRepository"]
        .as_bool()
        .ok_or_else(|| error(NO_PR))?;
    let head = match supplied
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| text(&pr["headRefName"]))
    {
        Some(head) => head.to_owned(),
        None => {
            let view = json(
                gh,
                &[
                    "pr",
                    "view",
                    &number.to_string(),
                    "--json",
                    "number,title,url,state,body,labels,baseRefName,headRefName,updatedAt",
                ],
                NO_PR,
            )?;
            text(&view["headRefName"])
                .ok_or_else(|| error(NO_PR))?
                .to_owned()
        }
    };
    let base = text(&pr["baseRefName"])
        .or_else(|| text(&repo["defaultBranchRef"]["name"]))
        .ok_or_else(|| error("Unable to resolve repository default branch"))?;
    let login = text(&pr["headRepositoryOwner"]["login"]);
    let ssh = text(&pr["headRepository"]["sshUrl"]);
    let url = text(&pr["headRepository"]["url"]);
    Ok(ChangeRequestCheckoutTarget {
        forge: "github".into(),
        number,
        base_ref: base.into(),
        local_branch_name: if cross {
            local_branch(&head, number, login)
        } else {
            head.clone()
        },
        head_ref: head,
        head_repository_owner: login.filter(|_| cross).map(str::to_owned),
        head_repository: cross.then(|| repository(login, url.or(ssh))),
        is_cross_repository: cross,
        checkout_refs: checkout_refs(&GitCli::new(gh.cwd), &format!("{owner}/{name}"), number),
        push_remote_url: ssh.or(url).filter(|_| cross).map(str::to_owned),
        track_origin_head: !cross,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::DaemonIntegrations;
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    fn run(
        pr: Value,
        supplied: Option<&str>,
        config: &str,
    ) -> (Result<ChangeRequestCheckoutTarget, GhError>, String) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(cwd)
                .status()
                .unwrap()
                .success()
        );
        fs::write(cwd.join(".git/config"), config).unwrap();
        let integrations = DaemonIntegrations {
            gh_program: cwd.join("fake-gh"),
            ..Default::default()
        };
        let program = &integrations.gh_program;
        let response = json!({"data":{"repository":{"pullRequest":pr}}});
        fs::write(
            program,
            format!(
                r#"#!/bin/sh
echo "$*" >> argv
case "$1 $2" in
 "repo view") echo '{{"owner":{{"login":"Acme"}},"name":"widgets"}}';;
 "api graphql") echo '{response}';;
 "pr view") echo '{{"headRefName":"from-view"}}';;
 *) exit 1;;
esac
"#
            ),
        )
        .unwrap();
        fs::set_permissions(program, fs::Permissions::from_mode(0o755)).unwrap();
        let gh = GhCli {
            host: "github.com",
            program,
            cwd,
        };
        let result = resolve_github_change_request_checkout(&gh, 42, supplied);
        (result, fs::read_to_string(cwd.join("argv")).unwrap())
    }

    fn pr() -> Value {
        json!({"number":42,"baseRefName":"main","headRefName":"feature","isCrossRepository":false,"headRepositoryOwner":{"login":"Acme"}})
    }

    #[test]
    fn same_repository() {
        let (result, argv) = run(pr(), None, "");
        let target = result.unwrap();
        assert_eq!(target.base_ref, "main");
        assert_eq!(target.local_branch_name, "feature");
        assert!(target.track_origin_head && !target.is_cross_repository);
        assert!(target.head_repository.is_none() && target.head_repository_owner.is_none());
        assert_eq!(
            target.checkout_refs,
            ["origin", "upstream"].map(|name| CheckoutRef {
                remote_name: Some(name.into()),
                remote_ref: "refs/pull/42/head".into(),
                expected_sha: None,
            })
        );
        assert_eq!(
            argv,
            format!(
                "repo view --json owner,name,parent,defaultBranchRef\napi graphql -f query={QUERY} -F owner=Acme -F name=widgets -F number=42\n"
            )
        );
    }

    #[test]
    fn fork_is_untrusted() {
        let mut value = pr();
        value["isCrossRepository"] = json!(true);
        value["headRepositoryOwner"] = json!({"login":"Dev"});
        value["headRepository"] =
            json!({"url":"https://github.com/Dev/fork","sshUrl":"git@github.com:Dev/fork.git"});
        let target = run(
            value,
            None,
            r#"[remote "origin"]
 url = git@github.com:Dev/fork.git
[remote "source"]
 url = git@github.com:acme/widgets.git
[remote "backup"]
 url = https://github.com/Acme/widgets
"#,
        )
        .0
        .unwrap();
        assert!(target.is_cross_repository && !target.track_origin_head);
        assert_eq!(target.head_repository.as_deref(), Some("Dev/fork"));
        assert_eq!(target.head_repository_owner.as_deref(), Some("Dev"));
        assert_eq!(target.local_branch_name, "dev/feature");
        assert_eq!(
            target.push_remote_url.as_deref(),
            Some("git@github.com:Dev/fork.git")
        );
        assert_eq!(
            target
                .checkout_refs
                .iter()
                .map(|r| r.remote_name.as_deref())
                .collect::<Vec<_>>(),
            [Some("source"), Some("backup")]
        );
    }

    #[test]
    fn supplied_ref_wins() {
        let target = run(pr(), Some(" override "), "").0.unwrap();
        assert_eq!(target.head_ref, "override");
        assert_eq!(target.local_branch_name, "override");
    }

    #[test]
    fn deleted_fork_falls_back_to_view() {
        let mut value = pr();
        value["isCrossRepository"] = json!(true);
        value["headRepositoryOwner"] = Value::Null;
        value["headRefName"] = json!(" ");
        let (result, argv) = run(value, Some(" "), "");
        let target = result.unwrap();
        assert_eq!(target.local_branch_name, "pr-42/from-view");
        assert_eq!(
            target.head_repository.as_deref(),
            Some("unknown repository")
        );
        assert!(argv.ends_with("pr view 42 --json number,title,url,state,body,labels,baseRefName,headRefName,updatedAt\n"));
    }

    #[test]
    fn missing_pr() {
        let (result, argv) = run(Value::Null, None, "");
        assert_eq!(result.unwrap_err().message(), "Pull request not found");
        assert!(!argv.contains("pr view"));
    }
}
