//! `checkout_*` request handlers (upstream v0.20.3
//! `session/checkout/checkout-session.ts`).

use paseo_core::workspace_provisioning::expand_tilde;
use paseo_protocol::{
    CheckoutCommitRequestPayload, CheckoutError, CheckoutErrorCode,
    CheckoutMutationResponsePayload, RequiredNullable, SessionOutboundMessage,
};

use super::{GIT_SNAPSHOT_TTL, GitRuntimeService, mutation};
use crate::router::SessionContext;

/// Which mutation a `checkout_*_request` asked for.
pub(crate) enum CheckoutMutation {
    Commit(Box<CheckoutCommitRequestPayload>),
    Pull { cwd: String, request_id: String },
    Push { cwd: String, request_id: String },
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

    /// Upstream `handleCheckoutCommitRequest`, `handleCheckoutPullRequest` and
    /// `handleCheckoutPushRequest`: run the mutation, refresh the checkout
    /// (pull and push also re-poll the forge), then answer.
    pub(crate) async fn handle_mutation(&self, ctx: &SessionContext, mutation: CheckoutMutation) {
        let paseo_home = self.paseo_home().to_path_buf();
        let (cwd, request_id) = match &mutation {
            CheckoutMutation::Commit(payload) => (payload.cwd.clone(), payload.request_id.clone()),
            CheckoutMutation::Pull { cwd, request_id }
            | CheckoutMutation::Push { cwd, request_id } => (cwd.clone(), request_id.clone()),
        };
        let invalidate_forge = !matches!(mutation, CheckoutMutation::Commit(_));
        let respond: fn(Box<CheckoutMutationResponsePayload>) -> SessionOutboundMessage =
            match &mutation {
                CheckoutMutation::Commit(_) => {
                    |payload| SessionOutboundMessage::CheckoutCommitResponse { payload }
                }
                CheckoutMutation::Pull { .. } => {
                    |payload| SessionOutboundMessage::CheckoutPullResponse { payload }
                }
                CheckoutMutation::Push { .. } => {
                    |payload| SessionOutboundMessage::CheckoutPushResponse { payload }
                }
            };
        let outcome = tokio::task::spawn_blocking(move || match mutation {
            CheckoutMutation::Commit(payload) => mutation::commit_changes(
                &payload.cwd,
                payload.message.as_deref(),
                payload.add_all.unwrap_or(true),
            ),
            CheckoutMutation::Pull { cwd, .. } => mutation::pull_current_branch(&cwd),
            CheckoutMutation::Push { cwd, .. } => mutation::push_current_branch(&cwd, &paseo_home),
        })
        .await
        .unwrap_or_else(|error| {
            Err(CheckoutError {
                code: CheckoutErrorCode::Unknown,
                message: error.to_string(),
            })
        });
        if outcome.is_ok() {
            // Upstream `notifyGitMutation`, on the cache key the status
            // handler and the observer use.
            let resolved = expand_tilde(&cwd);
            if invalidate_forge {
                self.invalidate_forge(&resolved);
            }
            self.refresh_git(&resolved, None).await;
            self.spawn_forge_refresh_if_due(&resolved);
        }
        ctx.send_session(respond(Box::new(CheckoutMutationResponsePayload {
            cwd,
            success: outcome.is_ok(),
            error: RequiredNullable::from(outcome.err()),
            request_id,
        })))
        .await;
    }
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
        let github = legacy
            || matches!(
                self.read_git(&cwd, Some(GIT_SNAPSHOT_TTL), false)
                    .await
                    .target,
                ForgeTarget::GitHub { .. }
            );
        let (auth, items, error) = if !github {
            (ForgeAuthState::NoRemote, Vec::new(), None)
        } else if request.kinds.as_ref().is_some_and(Vec::is_empty) {
            // No list calls means no auth failure in upstream's allSettled result.
            (ForgeAuthState::Authenticated, Vec::new(), None)
        } else {
            let service = self.clone();
            let _permit = self
                .inner
                .forge_permits
                .acquire()
                .await
                .expect("forge semaphore open");
            tokio::task::spawn_blocking(move || {
                let gh = GhCli {
                    program: &service.inner.gh_program,
                    cwd: std::path::Path::new(&cwd),
                };
                let auth = service.cached_auth_state(&gh);
                let items = if auth == ForgeAuthState::Authenticated {
                    gh.search(&request)
                } else {
                    Vec::new()
                };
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
