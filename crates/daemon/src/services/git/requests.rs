//! `checkout_*` request handlers (upstream v0.20.3
//! `session/checkout/checkout-session.ts`).

mod check_details;
mod pr_actions;
mod timeline;

pub(super) use timeline::{Failure, Timeline, sort as sort_timeline};

use std::sync::Arc;

use paseo_core::registry::{RegistryPaths, WorkspaceKind, WorkspaceRegistry};
use paseo_core::workspace_provisioning::expand_tilde;
use paseo_protocol::{
    CheckoutCommitRequestPayload, CheckoutDiffCompare, CheckoutDiffGetRequestPayload,
    CheckoutDiffGetResponsePayload, CheckoutDiffSubscriptionPayload,
    CheckoutDiscardChangesRequestPayload, CheckoutError, CheckoutMergeFromBaseRequestPayload,
    CheckoutMergeRequestPayload, CheckoutMutationResponsePayload,
    CheckoutSwitchBranchRequestPayload, CheckoutSwitchBranchResponsePayload, ParsedDiffFile,
    RequiredNullable, SessionOutboundMessage, StashListRequestPayload, StashListResponsePayload,
    StashPopRequestPayload, StashSaveRequestPayload, SubscribeCheckoutDiffRequestPayload,
    SubscribeCheckoutDiffResponsePayload,
};

use super::watch::{CheckoutWatch, DIFF_DEBOUNCE};
use super::{ForgePollClaim, GIT_SNAPSHOT_TTL, GitRuntimeService, branch, diff, mutation};
use crate::router::SessionContext;
use crate::services::access::grant::Needs;
use crate::services::workspace::WorkspaceUpdatePublisher;

/// Which mutation a `checkout_*_request` asked for.
pub(crate) enum CheckoutMutation {
    Commit(Box<CheckoutCommitRequestPayload>),
    StashSave(Box<StashSaveRequestPayload>),
    StashPop(Box<StashPopRequestPayload>),
    DiscardChanges(Box<CheckoutDiscardChangesRequestPayload>),
    Merge(Box<CheckoutMergeRequestPayload>),
    MergeFromBase(Box<CheckoutMergeFromBaseRequestPayload>),
    Pull { cwd: String, request_id: String },
    Push { cwd: String, request_id: String },
}

#[derive(PartialEq)]
struct DiffSnapshot {
    files: Vec<ParsedDiffFile>,
    error: RequiredNullable<CheckoutError>,
    diff_too_large: Option<bool>,
}

impl GitRuntimeService {
    /// Upstream `handleStatusRequest`.
    pub(crate) async fn handle_status_request(
        &self,
        ctx: &SessionContext,
        cwd: String,
        request_id: String,
    ) {
        let resolved = expand_tilde(&cwd);
        let snapshot = self.read_git(&resolved, None, false).await;
        self.spawn_forge_refresh_if_due(&resolved);
        let payload = snapshot.checkout_status(&cwd, &request_id);
        if let Some(facts) = &snapshot.git {
            let mut states = self.states();
            let observations = &mut states.entry(resolved).or_default().observations;
            observations.retain(|_, seen| !*seen.disconnected.borrow());
            observations.insert(
                ctx.connection_id(),
                super::CheckoutObservation {
                    head: facts.head_sha.clone(),
                    ahead: match facts.upstream {
                        super::UpstreamStatus::Tracked { ahead, .. } => ahead,
                        _ => 0,
                    },
                    disconnected: ctx.disconnect_watch(),
                },
            );
        }
        ctx.send_session(SessionOutboundMessage::CheckoutStatusResponse {
            payload: Box::new(payload),
        })
        .await;
    }

    /// Upstream `handleCheckoutPrStatusRequest`: answers from the snapshot,
    /// loading the forge half first when it was never loaded.
    pub(crate) async fn handle_pr_status_request(
        &self,
        ctx: &SessionContext,
        cwd: String,
        request_id: String,
    ) {
        // The cache is keyed by the expanded path, like the status handler's.
        let resolved = expand_tilde(&cwd);
        let snapshot = self.refresh_git(&resolved, Some(GIT_SNAPSHOT_TTL)).await;
        self.ensure_forge_loaded(&resolved).await;
        self.spawn_forge_refresh_if_due(&resolved);
        let snapshot = self.cached(&resolved).unwrap_or(snapshot);
        ctx.send_session(SessionOutboundMessage::CheckoutPrStatusResponse {
            payload: Box::new(snapshot.pr_status(&cwd, &request_id)),
        })
        .await;
    }

    pub(crate) async fn handle_refresh(
        &self,
        ctx: &SessionContext,
        cwd: String,
        request_id: String,
    ) {
        let resolved = expand_tilde(&cwd);
        self.invalidate_check_details(&resolved);
        self.invalidate_forge(&resolved);
        let snapshot = self.refresh_git(&resolved, None).await;
        let result = if snapshot.git.is_some() {
            // Join the per-cwd poll queue even when a previous forge result is cached.
            let claim = {
                let mut states = self.states();
                ForgePollClaim::new(self, &resolved, states.entry(resolved.clone()).or_default())
            };
            let service = self.clone();
            tokio::spawn(async move { service.poll_forge(claim, false).await })
                .await
                .map_err(|error| mutation::unknown(error.to_string()))
        } else {
            Err(mutation::not_git_repo(&cwd))
        };
        ctx.send_session(SessionOutboundMessage::CheckoutRefreshResponse {
            payload: response(cwd, request_id, result),
        })
        .await;
    }

    async fn after_mutation(&self, cwd: &str, invalidate: bool) {
        if invalidate {
            self.invalidate_check_details(cwd);
            self.invalidate_forge(cwd);
        }
        self.refresh_git(cwd, None).await;
        self.spawn_forge_refresh_if_due(cwd);
    }

    pub(crate) async fn handle_switch(
        &self,
        ctx: &SessionContext,
        payload: CheckoutSwitchBranchRequestPayload,
        publisher: WorkspaceUpdatePublisher,
    ) {
        let CheckoutSwitchBranchRequestPayload {
            cwd,
            branch,
            request_id,
        } = payload;
        let resolved = expand_tilde(&cwd);
        let name = branch.clone();
        let outcome = in_repo(resolved.clone(), move |path| {
            branch::switch_branch(path, &name)
        })
        .await;
        if outcome.is_ok() {
            self.after_mutation(&resolved, true).await;
            // The normal change sink runs asynchronously. Also await an upsert
            // here, including when the branch was already current. Only look up
            // IDs on disk; the publisher re-reads from the shared live registry.
            let file = RegistryPaths::new(self.paseo_home()).workspaces_file;
            let ids = tokio::task::spawn_blocking(move || {
                WorkspaceRegistry::new(file)
                    .list_active()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|row| row.cwd == resolved && row.kind != WorkspaceKind::Directory)
                    .map(|row| row.workspace_id)
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            for id in ids {
                publisher.publish_agent_status(&id).await;
            }
        }
        ctx.send_session(SessionOutboundMessage::CheckoutSwitchBranchResponse {
            payload: Box::new(CheckoutSwitchBranchResponsePayload {
                cwd,
                request_id,
                branch,
                success: outcome.is_ok(),
                source: outcome.as_ref().ok().copied(),
                error: RequiredNullable::from(outcome.err()),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_stash_list(
        &self,
        ctx: &SessionContext,
        payload: StashListRequestPayload,
    ) {
        let StashListRequestPayload {
            cwd,
            paseo_only,
            request_id,
        } = payload;
        let outcome = in_repo(expand_tilde(&cwd), move |path| {
            branch::stash_list(path, paseo_only.unwrap_or(true))
        })
        .await;
        let (entries, error) = list_result(outcome);
        ctx.send_session(SessionOutboundMessage::StashListResponse {
            payload: Box::new(StashListResponsePayload {
                cwd,
                request_id,
                entries,
                error,
            }),
        })
        .await;
    }

    pub(crate) async fn handle_diff(
        &self,
        ctx: &SessionContext,
        payload: CheckoutDiffGetRequestPayload,
    ) {
        let CheckoutDiffGetRequestPayload {
            cwd,
            compare,
            request_id,
        } = payload;
        let DiffSnapshot {
            files,
            error,
            diff_too_large,
        } = self.diff_snapshot(expand_tilde(&cwd), compare).await;
        ctx.send_session(SessionOutboundMessage::CheckoutDiffGetResponse {
            payload: Box::new(CheckoutDiffGetResponsePayload {
                cwd,
                request_id,
                files,
                error,
                diff_too_large,
            }),
        })
        .await;
    }

    async fn diff_snapshot(&self, resolved: String, compare: CheckoutDiffCompare) -> DiffSnapshot {
        let snapshot = self.refresh_git(&resolved, None).await;
        let outcome = blocking(move || {
            let facts = snapshot
                .git
                .as_ref()
                .ok_or_else(|| mutation::not_git_repo(&resolved))?;
            diff::get(&resolved, compare, facts).map_err(mutation::unknown)
        })
        .await;
        let (files, diff_too_large, error) = match outcome {
            Ok((_, Some(true))) => (
                Vec::new(),
                Some(true),
                RequiredNullable::from(Some(mutation::unknown("Diff too large to display"))),
            ),
            Ok((files, flag)) => (files, flag, RequiredNullable::null()),
            Err(error) => (Vec::new(), None, RequiredNullable::from(Some(error))),
        };
        DiffSnapshot {
            files,
            error,
            diff_too_large,
        }
    }

    pub(crate) async fn subscribe_diff(
        &self,
        ctx: &SessionContext,
        request: SubscribeCheckoutDiffRequestPayload,
    ) {
        let ids =
            match ctx.begin_subscription(&request.request_id, request.subscription_id.as_deref()) {
                Ok(ids) => ids,
                Err(message) => {
                    ctx.send_handler_error(
                        request.request_id,
                        "subscribe_checkout_diff_request",
                        message,
                    )
                    .await;
                    return;
                }
            };
        let subscription_id = ids.response_id.clone();
        let cwd = expand_tilde(&request.cwd);
        let compare = request.compare;
        // Observe before reading so changes during bootstrap remain pending.
        let wake = Arc::new(tokio::sync::Notify::new());
        let watch = CheckoutWatch::start(self, &cwd, wake.clone(), DIFF_DEBOUNCE).await;
        let mut previous = self.diff_snapshot(cwd.clone(), compare.clone()).await;
        let response = SubscribeCheckoutDiffResponsePayload {
            subscription_id: subscription_id.clone(),
            cwd: cwd.clone(),
            request_id: request.request_id,
            files: previous.files.clone(),
            error: previous.error.clone(),
            diff_too_large: previous.diff_too_large,
        };
        let place = serde_json::json!({"type": "subscribe_checkout_diff_request", "cwd": cwd});
        let owner = ids.id.clone();
        let outbound = ctx.subscription_outbound(&ids.id);
        let mut disconnect = ctx.disconnect_watch();
        let git = self.clone();
        let family = format!("diff:{subscription_id}");
        let (start, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            if ready.await.is_err() {
                return;
            }
            loop {
                tokio::select! {
                    _ = disconnect.wait_for(|closed| *closed) => return,
                    _ = async {
                        match &watch {
                            Some(watch) => watch.wait_for_change(&wake).await,
                            None => tokio::time::sleep(git.poll_interval()).await,
                        }
                    } => {}
                }
                let next = git.diff_snapshot(cwd.clone(), compare.clone()).await;
                if next == previous {
                    continue;
                }
                previous = next;
                let payload = CheckoutDiffSubscriptionPayload {
                    subscription_id: subscription_id.clone(),
                    cwd: cwd.clone(),
                    files: previous.files.clone(),
                    error: previous.error.clone(),
                    diff_too_large: previous.diff_too_large,
                };
                if !outbound
                    .send_session(SessionOutboundMessage::CheckoutDiffUpdate {
                        payload: Box::new(payload),
                    })
                    .await
                {
                    return;
                }
            }
        });
        for release in ctx.register_subscription(
            &family,
            ids,
            Box::new(move || {
                Box::pin(async move {
                    task.abort();
                    let _ = task.await;
                })
            }),
        ) {
            release().await;
        }
        ctx.hold_subscription_to(&owner, Needs::scope(place));
        if ctx
            .send_session(SessionOutboundMessage::SubscribeCheckoutDiffResponse {
                payload: Box::new(response),
            })
            .await
        {
            let _ = start.send(());
        }
    }

    pub(crate) async fn unsubscribe_diff(&self, ctx: &SessionContext, subscription_id: &str) {
        if let Some(release) = ctx.take_subscription_release(subscription_id) {
            release().await;
        }
    }

    pub(crate) async fn handle_mutation(
        &self,
        ctx: &SessionContext,
        mutation: CheckoutMutation,
        selection: Option<crate::integrations::GenerationSelection>,
    ) {
        use CheckoutMutation::*;
        type Respond = fn(Box<CheckoutMutationResponsePayload>) -> SessionOutboundMessage;
        let (cwd, request_id, respond): (&String, &String, Respond) = match &mutation {
            Commit(p) => (&p.cwd, &p.request_id, |payload| {
                SessionOutboundMessage::CheckoutCommitResponse { payload }
            }),
            Pull { cwd, request_id } => (cwd, request_id, |payload| {
                SessionOutboundMessage::CheckoutPullResponse { payload }
            }),
            Push { cwd, request_id } => (cwd, request_id, |payload| {
                SessionOutboundMessage::CheckoutPushResponse { payload }
            }),
            StashSave(p) => (&p.cwd, &p.request_id, |payload| {
                SessionOutboundMessage::StashSaveResponse { payload }
            }),
            StashPop(p) => (&p.cwd, &p.request_id, |payload| {
                SessionOutboundMessage::StashPopResponse { payload }
            }),
            DiscardChanges(p) => (&p.cwd, &p.request_id, |payload| {
                SessionOutboundMessage::CheckoutDiscardChangesResponse { payload }
            }),
            Merge(p) => (&p.cwd, &p.request_id, |payload| {
                SessionOutboundMessage::CheckoutMergeResponse { payload }
            }),
            MergeFromBase(p) => (&p.cwd, &p.request_id, |payload| {
                SessionOutboundMessage::CheckoutMergeFromBaseResponse { payload }
            }),
        };
        let (cwd, request_id) = (cwd.clone(), request_id.clone());
        let resolved = expand_tilde(&cwd);
        let is_merge = matches!(mutation, Merge(_) | MergeFromBase(_));
        let invalidate = is_merge || matches!(mutation, Pull { .. } | Push { .. });
        let snapshot = if is_merge {
            Some(self.refresh_git(&resolved, None).await)
        } else {
            None
        };
        let home = self.paseo_home().to_owned();
        let generator = self.generator.clone();
        let path = resolved.clone();
        let outcome = blocking(move || {
            let facts = || {
                snapshot
                    .as_ref()
                    .and_then(|s| s.git.as_ref())
                    .ok_or_else(|| mutation::not_git_repo(&path))
            };
            match mutation {
                Commit(p) => mutation::commit_changes(
                    &path,
                    p.message.as_deref(),
                    p.add_all.unwrap_or(true),
                    p.paths.as_deref(),
                    generator.as_ref(),
                    &home,
                    selection,
                )?,
                Pull { .. } => mutation::pull_current_branch(&path)?,
                Push { .. } => mutation::push_current_branch(&path, &home)?,
                StashSave(p) => {
                    mutation::require_git_repo(&path)?;
                    branch::stash_save(&path, p.branch.as_deref())?;
                }
                StashPop(p) => {
                    mutation::require_git_repo(&path)?;
                    branch::stash_pop(&path, p.stash_index)?;
                }
                DiscardChanges(p) => mutation::discard_changes(&path, &p.paths)?,
                Merge(p) => return branch::merge(&path, &p, facts()?).map(Some),
                MergeFromBase(p) => branch::merge_from_base(&path, &p, facts()?)?,
            }
            Ok(None)
        })
        .await;
        if let Ok(Some(target)) = &outcome
            && target != &resolved
        {
            self.after_mutation(target, true).await;
        }
        if outcome.is_ok() || is_merge {
            self.after_mutation(&resolved, invalidate).await;
        }
        ctx.send_session(respond(response(cwd, request_id, outcome.map(|_| ()))))
            .await;
    }
}

async fn blocking<T: Send + 'static>(
    op: impl FnOnce() -> Result<T, CheckoutError> + Send + 'static,
) -> Result<T, CheckoutError> {
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|error| mutation::unknown(error.to_string()))?
}

async fn in_repo<T: Send + 'static>(
    cwd: String,
    op: impl FnOnce(&str) -> Result<T, CheckoutError> + Send + 'static,
) -> Result<T, CheckoutError> {
    blocking(move || {
        mutation::require_git_repo(&cwd)?;
        op(&cwd)
    })
    .await
}

fn list_result<T>(
    result: Result<Vec<T>, CheckoutError>,
) -> (Vec<T>, RequiredNullable<CheckoutError>) {
    match result {
        Ok(items) => (items, RequiredNullable::null()),
        Err(error) => (Vec::new(), RequiredNullable::from(Some(error))),
    }
}

fn response(
    cwd: String,
    request_id: String,
    result: Result<(), CheckoutError>,
) -> Box<CheckoutMutationResponsePayload> {
    Box::new(CheckoutMutationResponsePayload {
        cwd,
        success: result.is_ok(),
        error: RequiredNullable::from(result.err()),
        request_id,
    })
}

impl GitRuntimeService {
    pub(crate) async fn handle_forge_search(
        &self,
        ctx: &SessionContext,
        request: paseo_protocol::ForgeSearchRequest,
        legacy: bool,
    ) {
        use super::forge::{ForgeAuthState, ForgeTarget, GhCli};
        use paseo_protocol::{ForgeSearchResponse, GithubSearchResponse};

        let cwd = expand_tilde(&request.cwd);
        let request_id = request.request_id.clone();
        // The legacy RPC always targets GitHub, independent of the origin.
        let target = if legacy {
            ForgeTarget::GitHub {
                web_host: "github.com".to_owned(),
            }
        } else {
            self.read_git(&cwd, Some(GIT_SNAPSHOT_TTL), false)
                .await
                .target
                .clone()
        };
        let (auth, items, error) = match target {
            ForgeTarget::GitHub { .. } if request.kinds.as_ref().is_some_and(Vec::is_empty) => {
                // No list calls means no auth failure in upstream's allSettled result.
                (ForgeAuthState::Authenticated, Vec::new(), None)
            }
            ForgeTarget::GitHub { web_host } => {
                let service = self.clone();
                let _permit = self
                    .inner
                    .forge_permits
                    .acquire()
                    .await
                    .expect("forge semaphore open");
                tokio::task::spawn_blocking(move || {
                    let gh = GhCli {
                        host: &web_host,
                        program: &service.inner.gh_program,
                        cwd: std::path::Path::new(&cwd),
                    };
                    let (auth, items) = gh.search(&request);
                    (auth, items, None)
                })
                .await
                .unwrap_or_else(|e| {
                    (
                        ForgeAuthState::Unauthenticated,
                        Vec::new(),
                        Some(e.to_string()),
                    )
                })
            }
            _ => (ForgeAuthState::NoRemote, Vec::new(), None),
        };
        let auth_state = Some(auth.as_str().to_owned());
        let error = RequiredNullable::from(error);
        let response = if legacy {
            let enabled = Some(auth == ForgeAuthState::Authenticated);
            let items = items
                .into_iter()
                .map(|item| {
                    let mut value = serde_json::json!(item);
                    if value["kind"] == "change_request" {
                        value["kind"] = "pr".into();
                    }
                    value
                })
                .collect();
            SessionOutboundMessage::GithubSearchResponse {
                payload: Box::new(GithubSearchResponse {
                    items,
                    features_enabled: enabled,
                    github_features_enabled: enabled,
                    auth_state,
                    error,
                    request_id,
                }),
            }
        } else {
            SessionOutboundMessage::ForgeSearchResponse {
                payload: Box::new(ForgeSearchResponse {
                    items,
                    auth_state,
                    error,
                    request_id,
                }),
            }
        };
        ctx.send_session(response).await;
    }
}
