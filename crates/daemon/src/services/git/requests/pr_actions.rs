//! Checkout PR creation and direct merge (upstream checkout-session.ts).
use std::path::Path;

use paseo_core::workspace_provisioning::expand_tilde;
use paseo_protocol::{
    CheckoutError, CheckoutPrCreateRequestPayload, CheckoutPrCreateResponsePayload,
    CheckoutPrMergeMethod as Method, CheckoutPrMergeRequestPayload, CheckoutPrStatus,
    OptionalNullable, RequiredNullable, SessionOutboundMessage,
};
use serde::Deserialize;
use serde_json::Value;

use super::super::{
    ForgePollClaim, GitRuntimeService, PollMode, branch, commit_message,
    forge::{ForgeTarget, GhCli, origin_repo},
    gitea::Tea,
    gitlab,
    mutation::{not_git_repo, require_git_repo, run_git, unknown},
    normalize_pr_status,
    snapshot::current_branch,
};
use super::{blocking, response};
use crate::router::SessionContext;

const AUTO_MERGE: &str = "Direct merge is not available because auto-merge is already enabled";
const NO_NUMBER: &str = "Unable to determine current change request number for merge";

impl GitRuntimeService {
    // Both Gitea and Forgejo use tea for create and direct merge.
    pub(crate) const PR_WRITE_UNSUPPORTED_FORGES: &[&str] = &[];

    pub(crate) async fn handle_pr_create(
        &self,
        ctx: &SessionContext,
        request: Box<CheckoutPrCreateRequestPayload>,
        selection: Option<crate::integrations::GenerationSelection>,
    ) {
        let cwd = request.cwd.clone();
        let request_id = request.request_id.clone();
        let resolved = expand_tilde(&cwd);
        let path = resolved.clone();
        let snapshot = self.refresh_git(&resolved, None).await;
        let service = self.clone();
        let result = blocking(move || {
            let git = require_git_repo(&path)?;
            let facts = snapshot.git.as_ref().ok_or_else(|| not_git_repo(&path))?;
            let inner = &service.inner;
            let url = facts.remote_url.as_deref().unwrap_or_default();
            let target = inner.resolver.resolve(
                url,
                snapshot.target.clone(),
                &inner.gh_program,
                &inner.glab_program,
                &inner.tea_program,
                &inner.ssh_program,
                git.cwd(),
            );
            if matches!(target, ForgeTarget::None | ForgeTarget::Unresolved { .. }) {
                return Err(unknown(format!(
                    "No supported forge remote is configured for {path}"
                )));
            }
            let head = current_branch(&git)
                .ok_or_else(|| unknown("Unable to determine head branch for PR"))?;
            let (reference, base) = branch::pr_base(facts, request.base_ref.as_deref())?;
            let (title, body) = commit_message::resolve_pr_text(
                &git,
                request.title.as_deref(),
                request.body.as_deref(),
                Some(reference),
                service.generator.as_ref(),
                service.paseo_home(),
                selection.as_ref(),
            );
            run_git(git.cwd(), &["push", "-u", "origin", &head])?;
            match target {
                ForgeTarget::GitHub { web_host } => {
                    let gh = GhCli {
                        host: &web_host,
                        program: &inner.gh_program,
                        cwd: git.cwd(),
                    };
                    github_create(&gh, url, &title, &body, &head, &base)
                }
                ForgeTarget::GitLab { web_host } => {
                    let output = gitlab::mr_write(
                        &inner.glab_program,
                        git.cwd(),
                        &web_host,
                        &[
                            "mr",
                            "create",
                            "--title",
                            &title,
                            "--description",
                            &body,
                            "--source-branch",
                            &head,
                            "--target-branch",
                            &base,
                            "--yes",
                        ],
                    )
                    .map_err(unknown)?;
                    gitlab_created(&output)
                }
                ForgeTarget::Gitea { web_host, .. } => {
                    let tea = Tea {
                        program: &inner.tea_program,
                        cwd: git.cwd(),
                    };
                    let login = tea.login_for_origin(&web_host);
                    let args = gitea_write_args(
                        login
                            .as_ref()
                            .map(|(login, repo)| (login.as_str(), repo.as_str())),
                        &[
                            "pr",
                            "create",
                            "--title",
                            &title,
                            "--description",
                            &body,
                            "--head",
                            &head,
                            "--base",
                            &base,
                        ],
                    );
                    let output = tea.pr_write(&args).map_err(unknown)?;
                    let pattern = regex::Regex::new(r"https?://\S+/pulls/([0-9]+)").unwrap();
                    let captures = pattern.captures(&output).ok_or_else(|| {
                        unknown("tea reported a created pull request but returned no URL")
                    })?;
                    let number = captures[1]
                        .parse()
                        .map_err(|_| unknown("Invalid Gitea PR number"))?;
                    Ok((captures[0].to_owned(), number))
                }
                _ => unreachable!("checked before pushing"),
            }
        })
        .await;
        if result.is_ok() {
            self.after_mutation(&resolved, true).await;
        }
        let (url, number, error) = match result {
            Ok((url, number)) => (Some(url), Some(number), None),
            Err(error) => (None, None, Some(error)),
        };
        ctx.send_session(SessionOutboundMessage::CheckoutPrCreateResponse {
            payload: Box::new(CheckoutPrCreateResponsePayload {
                cwd,
                url: RequiredNullable(url),
                number: RequiredNullable(number),
                error: RequiredNullable(error),
                request_id,
            }),
        })
        .await;
    }

    pub(crate) async fn handle_pr_merge(
        &self,
        ctx: &SessionContext,
        request: Box<CheckoutPrMergeRequestPayload>,
    ) {
        let resolved = expand_tilde(&request.cwd);
        let result = self.merge_pr(&resolved, request.merge_method).await;
        if result.is_ok() {
            self.after_mutation(&resolved, true).await;
        }
        ctx.send_session(SessionOutboundMessage::CheckoutPrMergeResponse {
            payload: response(request.cwd, request.request_id, result),
        })
        .await;
    }

    async fn merge_pr(&self, cwd: &str, method: Method) -> Result<(), CheckoutError> {
        let claim =
            ForgePollClaim::new(self, cwd, self.states().entry(cwd.to_owned()).or_default());
        let fresh = self
            .run_poll(claim, PollMode::Force)
            .await
            .ok_or_else(|| unknown(NO_NUMBER))?;
        let pr = fresh
            .forge
            .as_ref()
            .and_then(|f| f.pull_request.as_ref())
            .ok_or_else(|| unknown(NO_NUMBER))?;
        let number = pr.number.ok_or_else(|| unknown(NO_NUMBER))?.to_string();
        let url = pr.url.clone();
        let status = normalize_pr_status(pr, fresh.forge_id().as_deref());
        let inner = self.inner.clone();
        let path = cwd.to_owned();
        blocking(move || {
            let cwd = Path::new(&path);
            let flag = format!("--{}", method.as_str());
            match &fresh.target {
                ForgeTarget::GitHub { web_host } => {
                    validate_github(&status, method)?;
                    let gh = GhCli {
                        host: web_host,
                        program: &inner.gh_program,
                        cwd,
                    };
                    gh.run(&["pr", "merge", &url, &flag])
                        .map_err(|e| unknown(e.message()))?;
                }
                ForgeTarget::GitLab { web_host } => {
                    validate_gitlab(&status)?;
                    let mut args = vec!["mr", "merge", &number, "--auto-merge=false", "--yes"];
                    if !matches!(method, Method::Merge) {
                        args.push(&flag);
                    }
                    gitlab::mr_write(&inner.glab_program, cwd, web_host, &args).map_err(unknown)?;
                }
                ForgeTarget::Gitea { web_host, .. } => {
                    validate_gitea(&status)?;
                    let tea = Tea {
                        program: &inner.tea_program,
                        cwd,
                    };
                    let login = tea.login_for_origin(web_host);
                    let args = gitea_write_args(
                        login
                            .as_ref()
                            .map(|(login, repo)| (login.as_str(), repo.as_str())),
                        &["pr", "merge", &number, "--style", method.as_str()],
                    );
                    tea.pr_write(&args).map_err(unknown)?;
                }
                _ => {
                    return Err(unknown(format!(
                        "No supported forge remote is configured for {path}"
                    )));
                }
            }
            Ok(())
        })
        .await
    }
}

fn gitea_write_args<'a>(target: Option<(&'a str, &'a str)>, args: &[&'a str]) -> Vec<&'a str> {
    let mut args = args.to_vec();
    if let Some((login, repo)) = target {
        args.extend(["--login", login, "--repo", repo]);
    }
    args
}

fn repo_view(gh: &GhCli<'_>, origin: Option<&str>) -> Option<String> {
    let mut args = vec!["repo", "view"];
    args.extend(origin);
    args.extend(["--json", "owner,name,parent,defaultBranchRef"]);
    let repo: Value = serde_json::from_str(&gh.run(&args).ok()?).ok()?;
    let owner = repo["owner"]["login"].as_str()?;
    let name = repo["name"].as_str()?;
    Some(format!("{owner}/{name}"))
}

fn github_create(
    gh: &GhCli<'_>,
    remote: &str,
    title: &str,
    body: &str,
    head: &str,
    base: &str,
) -> Result<(String, u64), CheckoutError> {
    let origin = origin_repo(remote);
    let slug = if let Some(origin) = &origin {
        gh.run(&["repo", "set-default", "--view"])
            .ok()
            .and_then(|url| origin_repo(url.trim()))
            .unwrap_or_else(|| origin.clone())
    } else {
        repo_view(gh, None).ok_or_else(|| {
            unknown("Unable to resolve GitHub repository for pull request creation")
        })?
    };
    let mut head = head.to_owned();
    if let Some(origin) = origin
        && !origin.eq_ignore_ascii_case(&slug)
        && !head.contains(':')
    {
        let current = repo_view(gh, Some(&origin)).unwrap_or(origin);
        if !current.eq_ignore_ascii_case(&slug)
            && let Some((owner, _)) = current.split_once('/')
        {
            head = format!("{owner}:{head}");
        }
    }
    let output = gh
        .run(&[
            "api",
            "-X",
            "POST",
            &format!("repos/{slug}/pulls"),
            "-f",
            &format!("title={title}"),
            "-f",
            &format!("head={head}"),
            "-f",
            &format!("base={base}"),
            "-f",
            &format!("body={body}"),
        ])
        .map_err(|e| unknown(e.message()))?;
    #[derive(Deserialize)]
    struct Created {
        html_url: String,
        number: u64,
    }
    let pr: Created = serde_json::from_str(&output).map_err(|e| unknown(e.to_string()))?;
    Ok((pr.html_url, pr.number))
}

fn gitlab_created(output: &str) -> Result<(String, u64), CheckoutError> {
    let url = output
        .split_whitespace()
        .find(|s| s.starts_with("https://") || s.starts_with("http://"))
        .ok_or_else(|| {
            unknown("GitLab merge request was created but no URL was returned by glab")
        })?;
    let iid = url
        .rsplit_once("/merge_requests/")
        .and_then(|(_, tail)| tail.split(['/', '?', '#']).next()?.parse().ok())
        .ok_or_else(|| {
            unknown(format!(
                "GitLab merge request URL did not contain an iid: {url}"
            ))
        })?;
    Ok((url.to_owned(), iid))
}

fn validate_github(status: &CheckoutPrStatus, method: Method) -> Result<(), CheckoutError> {
    let facts = status
        .github
        .as_ref()
        .ok_or_else(|| unknown("GitHub merge facts are unavailable for this pull request"))?;
    if !matches!(
        facts.merge_state_status.as_deref(),
        Some("CLEAN" | "HAS_HOOKS")
    ) {
        return Err(unknown(
            "GitHub does not report this pull request as ready for direct merge",
        ));
    }
    if facts.is_merge_queue_enabled || facts.is_in_merge_queue {
        return Err(unknown(
            "Direct merge is not available because this repository uses a merge queue",
        ));
    }
    if facts.auto_merge_request.is_some() {
        return Err(unknown(AUTO_MERGE));
    }
    let allowed = match method {
        Method::Merge => facts.repository.merge_commit_allowed,
        Method::Squash => facts.repository.squash_merge_allowed,
        Method::Rebase => facts.repository.rebase_merge_allowed,
    };
    if !allowed {
        return Err(unknown(format!(
            "Direct merge is not available because {} is disabled",
            method.as_str()
        )));
    }
    Ok(())
}

fn validate_gitlab(status: &CheckoutPrStatus) -> Result<(), CheckoutError> {
    let facts = match &status.forge_specific {
        OptionalNullable::Value(facts) if facts["forge"] == "gitlab" => facts,
        _ => {
            return Err(unknown(
                "GitLab merge facts are unavailable for this merge request",
            ));
        }
    };
    if facts["mergeWhenPipelineSucceeds"] == true {
        return Err(unknown(AUTO_MERGE));
    }
    let ready = match facts["detailedMergeStatus"].as_str() {
        Some(status) => status == "mergeable",
        None => facts["mergeStatus"] == "can_be_merged" && facts["hasConflicts"] != true,
    };
    if !ready {
        return Err(unknown(
            "GitLab does not report this merge request as ready for direct merge",
        ));
    }
    Ok(())
}

fn validate_gitea(status: &CheckoutPrStatus) -> Result<(), CheckoutError> {
    let facts = match &status.forge_specific {
        OptionalNullable::Value(facts) if facts["forge"] == "gitea" => facts,
        _ => {
            return Err(unknown(
                "Gitea merge facts are unavailable for this pull request",
            ));
        }
    };
    if facts["hasMerged"] == true {
        return Err(unknown("This pull request is already merged"));
    }
    if facts["mergeable"] != true {
        return Err(unknown(
            "Gitea does not report this pull request as ready for direct merge",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gitea_write_args_append_selected_login_and_repo() {
        let create = gitea_write_args(
            Some(("f", "o/r")),
            &["pr", "create", "--title", "T", "--head", "h", "--base", "b"],
        );
        assert_eq!(
            create,
            [
                "pr", "create", "--title", "T", "--head", "h", "--base", "b", "--login", "f",
                "--repo", "o/r"
            ]
        );
        let merge = gitea_write_args(
            Some(("f", "o/r")),
            &["pr", "merge", "42", "--style", "squash"],
        );
        assert_eq!(
            merge,
            [
                "pr", "merge", "42", "--style", "squash", "--login", "f", "--repo", "o/r"
            ]
        );
        assert_eq!(gitea_write_args(None, &["pr", "merge"]), ["pr", "merge"]);
    }
}
