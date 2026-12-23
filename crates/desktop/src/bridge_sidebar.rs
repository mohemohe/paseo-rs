//! The sidebar's requests on the bridge's events connection: pinning, workspace creation, the
//! agent history read, usage reports and the header's git actions. They are sent without waiting
//! (as upstream's client does), and their replies are matched by request id as they arrive among
//! the connection's other frames, so a slow push never holds up prompts or directory updates.
//!
//! Also the UI projections of descriptor git/GitHub data, agent history entries and usage
//! reports.

use crate::state::BranchStep;
use std::collections::{BTreeMap, BTreeSet};

use paseo_client::{
    agent_usage_reports_request, checkout_commit_request, checkout_merge_from_base_request,
    checkout_merge_request, checkout_pull_request, checkout_push_request, checkout_refresh_request,
    new_request_id, provider_usage_list_request, usage_list_reports_request,
    workspace_pin_set_request,
};
use paseo_protocol::checkout::{
    CheckoutMergeStrategy, CheckoutStatusPayload, CheckoutUpstreamState,
};
use paseo_protocol::forge::{
    CheckoutPrStatus, CheckoutPrStatusPayload, PullRequestCheck, PullRequestCheckStatus,
    PullRequestChecksStatus, PullRequestReviewDecision, PullRequestState, WorkspacePullRequest,
};
use paseo_protocol::usage::{
    AvailableUsageReport, ProviderUsage, ProviderUsageStatus, UsageAccount, UsageEntryReport,
    UsageErrorReport, UsageProblem, UsageReportEntry, UsageTone as WireTone,
};
use paseo_protocol::workspace::{
    WorkspaceCreateRequestPayload, WorkspaceCreateSource, WorkspaceDescriptor,
    WorkspaceProjectDescriptor, WorkspaceStatus,
};
use paseo_protocol::{
    AgentDirectoryFilter, AgentDirectoryResponseEntry, AgentSnapshot, AgentSort, AgentSortKey,
    FetchAgentHistoryRequestPayload, OptionalNullable, PageRequest, SessionInboundMessage,
    SessionOutboundMessage, SortDirection,
};

use crate::agent_usage::AgentRef;
use crate::bridge::{
    AddProjectAction, AddProjectResult, BridgeEvent, HistoryQuery, LabelSubscription, ProjectReply,
    RemoveProjectError, WorkspaceAction,
};
use crate::i18n::{Lang, LangHandle, tr, trf};
use crate::sidebar_model::{
    CheckKind, CheckStatus, ChecksStatus, DiffStat, PrCheck, PrPipeline, PrReview, PrState,
    ProjectInfo, PullRequestDetails, PullRequestHint, StatusBucket, UsageBalanceView,
    UsageDetailView, UsageGlyph, UsageReportView, UsageTone, UsageWindowView, check_quarters,
    check_summary, pr_number_from_url,
};
use crate::state::{
    GitAction, GitPr, GitRequest, GitSummary, GitSyncRemotes, GitUpstreamState, HistoryEntry,
    PrMethod, WorkspaceKind,
};

/// Upstream's history page size (`AGENT_HISTORY_PAGE_LIMIT`).
const HISTORY_PAGE_LIMIT: u32 = 200;

fn history_payload(query: HistoryQuery) -> Box<FetchAgentHistoryRequestPayload> {
    let HistoryQuery {
        request_id,
        search,
        cursor,
        archived_only,
        workspace_id,
        limit: page_limit,
    } = query;
    let (limit, key) = if workspace_id.is_some() {
        (5, AgentSortKey::ArchivedAt)
    } else if archived_only {
        (HISTORY_PAGE_LIMIT, AgentSortKey::ArchivedAt)
    } else {
        (HISTORY_PAGE_LIMIT, AgentSortKey::UpdatedAt)
    };
    let limit = page_limit.unwrap_or(limit);

    Box::new(FetchAgentHistoryRequestPayload {
        request_id,
        search,
        filter: archived_only.then(|| AgentDirectoryFilter {
            query: None,
            exclude_subagents: workspace_id.is_some().then_some(true),
            workspace_id,
            cwd: None,
            labels: None,
            project_keys: None,
            statuses: None,
            include_archived: None,
            archived_only: Some(true),
            requires_attention: None,
            thinking_option_id: Default::default(),
            include_internal: None,
            include_background: None,
        }),
        sort: Some(vec![AgentSort {
            key,
            direction: SortDirection::Desc,
        }]),
        page: Some(PageRequest {
            limit: paseo_protocol::validated::PageLimit::new(limit).expect("valid history limit"),
            cursor: cursor
                .and_then(|value| paseo_protocol::validated::NonEmptyString::new(value).ok()),
        }),
    })
}

/// What a request sent by [`SidebarRequests`] was for.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Pending {
    Branches {
        workspace_id: String,
        reply: crate::bridge::BranchReply<Vec<String>>,
    },
    Stashes {
        workspace_id: String,
        target: String,
    },
    Action(WorkspaceAction),
    Pin {
        workspace_id: String,
    },
    CreateWorkspace,
    History,
    Refresh(String),
    Usage,
    AgentUsage {
        agent: AgentRef,
        request_id: u64,
    },
    Git {
        workspace_id: String,
        action: GitAction,
        cwd: String,
        /// The push half of プルしてプッシュ, sent after its pull succeeded.
        pushing: bool,
    },
}

/// What a frame meant for the sidebar: events for the UI, and a workspace the directory should
/// list before them.
#[derive(Debug, Default)]
pub(crate) struct SidebarObserved {
    pub(crate) events: Vec<BridgeEvent>,
    pub(crate) created_workspace: Option<WorkspaceDescriptor>,
    /// A request to send next (プルしてプッシュ's push once its pull succeeded).
    pub(crate) follow_up: Option<SessionInboundMessage>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CheckoutFacts {
    pub(crate) forge_host: Option<String>,
    branch: Option<String>,
    is_dirty: Option<bool>,
    ahead: Option<u64>,
    behind: Option<u64>,
    ahead_of_base: u64,
    behind_of_base: u64,
    base_ref: Option<String>,
    comparison_base_ref: OptionalNullable<String>,
    on_base: bool,
    can_merge_locally: bool,
    has_remote: bool,
    remote_url: Option<String>,
    repo_root: Option<String>,
    worktree_relative_cwd: OptionalNullable<String>,
    is_paseo_owned_worktree: bool,
    upstream: Option<GitUpstreamState>,
    remotes: Option<GitSyncRemotes>,
    first_push: bool,
}

/// Upstream readBaseBranchRelation. A remote other than origin is not a local merge target.
/// Older hosts omit baseRefBranch, so infer the relation from the spelling of the ref.
fn base_relation(status: &CheckoutStatusPayload, base: &str) -> (bool, bool) {
    let Some(current) = status.current_branch.as_option() else {
        return (false, false);
    };
    if !status.base_ref_branch.is_missing() {
        return status
            .base_ref_branch
            .as_value()
            .map_or((false, false), |target| {
                let local = target
                    .remote
                    .as_option()
                    .is_none_or(|remote| remote == "origin");
                (target.is_current, local && target.branch != *current)
            });
    }
    let local = base
        .strip_prefix("refs/heads/")
        .or_else(|| base.strip_prefix("origin/"))
        .unwrap_or(base);
    let target = base.strip_prefix("refs/remotes/origin/").unwrap_or(local);
    let supported = !base.starts_with("refs/remotes/") || base.starts_with("refs/remotes/origin/");
    (local == current, supported && target != current)
}

impl CheckoutFacts {
    pub(crate) fn from_status(status: &CheckoutStatusPayload) -> Option<Self> {
        if !status.is_git || !status.error.is_null() {
            return None;
        }
        let base_ref = if status.base_ref_exact.is_missing() {
            status.base_ref.as_option()
        } else {
            status.base_ref_exact.as_value()
        }
        .filter(|base| !base.trim().is_empty());
        let (on_base, can_merge_locally) =
            base_ref.map_or((false, false), |base| base_relation(status, base));
        let upstream = status.upstream_state.as_ref().map(|state| match state {
            CheckoutUpstreamState::Tracked => GitUpstreamState::Tracked,
            CheckoutUpstreamState::None => GitUpstreamState::None,
            CheckoutUpstreamState::Gone => GitUpstreamState::Gone,
            _ => GitUpstreamState::Unknown,
        });
        let remotes = (!status.pull_remote.is_missing() && !status.push_remote.is_missing())
            .then_some(GitSyncRemotes {
                pull: status.pull_remote.as_value().is_some(),
                push: status.push_remote.as_value().is_some(),
            });
        Some(Self {
            forge_host: status.forge_web.as_ref().map(|web| web.host.clone()),
            branch: status.current_branch.as_option().cloned(),
            is_dirty: status.is_dirty.as_option().copied(),
            ahead: status.ahead_of_origin.as_option().copied().map(count),
            behind: status.behind_of_origin.as_option().copied().map(count),
            ahead_of_base: status
                .ahead_behind
                .as_option()
                .map_or(0, |ab| count(ab.ahead)),
            behind_of_base: status
                .ahead_behind
                .as_option()
                .map_or(0, |ab| count(ab.behind)),
            base_ref: base_ref.cloned(),
            comparison_base_ref: status.comparison_base_ref.clone(),
            on_base,
            can_merge_locally,
            has_remote: status.has_remote,
            remote_url: status.remote_url.as_option().cloned(),
            repo_root: status.repo_root.as_option().cloned(),
            worktree_relative_cwd: status.worktree_relative_cwd.clone(),
            is_paseo_owned_worktree: status.is_paseo_owned_worktree,
            upstream,
            remotes,
            first_push: status.first_push_remote.as_value().is_some(),
        })
    }

    pub(crate) fn apply(&self, workspace: &WorkspaceDescriptor, git: &mut Option<GitSummary>) {
        // A status may arrive before the descriptor has its first gitRuntime.
        if workspace
            .git_runtime
            .as_value()
            .is_none_or(|runtime| runtime.current_branch.as_value() == self.branch.as_ref())
        {
            let git = git.get_or_insert_default();
            git.is_dirty = self.is_dirty.unwrap_or(git.is_dirty);
            git.ahead = self.ahead;
            git.behind = self.behind;
            git.ahead_of_base = self.ahead_of_base;
            git.behind_of_base = self.behind_of_base;
            git.base_ref.clone_from(&self.base_ref);
            git.comparison_base_ref
                .clone_from(&self.comparison_base_ref);
            git.on_base = self.on_base;
            git.can_merge_locally = self.can_merge_locally;
            git.has_remote = self.has_remote;
            git.remote_url.clone_from(&self.remote_url);
            git.repo_root.clone_from(&self.repo_root);
            git.worktree_relative_cwd
                .clone_from(&self.worktree_relative_cwd);
            git.is_paseo_owned_worktree = self.is_paseo_owned_worktree;
            git.upstream_state = self.upstream;
            git.sync_remotes = self.remotes;
            git.has_first_push_remote = self.first_push;
        }
    }
}

/// The sidebar requests in flight on one connection and the usage reports read on it.
#[derive(Debug, Default)]
pub(crate) struct SidebarRequests {
    lang: LangHandle,
    pub(crate) labels: Option<LabelSubscription>,
    pending: BTreeMap<String, Pending>,
    project_actions: BTreeMap<String, PendingProjectAction>,
    add_projects: BTreeMap<String, ProjectReply<Result<AddProjectResult, String>>>,
    project_removals: BTreeMap<String, ProjectRemoval>,
    // Keep only the latest header read per cwd, separate from archive preflights.
    checkout_reads: BTreeMap<String, String>,
    selected_checkout: Option<(String, String)>,
    refresh_checkout: Option<String>,
    commits_awaiting_status: BTreeMap<String, Vec<String>>,
    pub(crate) legacy_usage: bool,
    /// Usage reports by id, in the order they first arrived.
    usage: Vec<UsageReportEntry>,
    /// The report ids each usage read in flight has streamed so far.
    usage_listed: BTreeMap<String, BTreeSet<String>>,
    /// The report ids agents' own usage reads listed, which pushes also update.
    agent_reports: BTreeSet<String>,
}

#[derive(Debug)]
struct ProjectRemoval {
    project_id: String,
    reply: ProjectReply<Result<(), RemoveProjectError>>,
}

#[derive(Debug)]
struct PendingProjectAction {
    project_id: String,
    reply: crate::bridge::ProjectReply<Result<Option<String>, String>>,
}

impl SidebarRequests {
    pub(crate) fn new(lang: LangHandle) -> Self {
        Self {
            lang,
            ..Self::default()
        }
    }

    pub(crate) fn add_project_request(
        &mut self,
        action: AddProjectAction,
        reply: ProjectReply<Result<AddProjectResult, String>>,
    ) -> Option<SessionInboundMessage> {
        let id = new_request_id();
        match action.request(&id) {
            Ok(request) => {
                self.add_projects.insert(id, reply);
                Some(request)
            }
            Err(error) => {
                // Only locally built validation errors reach this branch.
                reply.send(Err(tr(self.lang.get(), &error).to_owned()));
                None
            }
        }
    }

    pub(crate) fn finish_add_project(
        &mut self,
        message: &SessionOutboundMessage,
        register: impl FnOnce(&WorkspaceProjectDescriptor),
    ) -> bool {
        let Some(id) = AddProjectResult::response_id(message) else {
            return false;
        };
        if let Some(reply) = self.add_projects.remove(id) {
            reply.send(AddProjectResult::response(
                message,
                register,
                self.lang.get(),
            ));
        }
        true
    }

    pub(crate) fn project_request(
        &mut self,
        project_id: String,
        action: crate::bridge::ProjectAction,
        reply: crate::bridge::ProjectReply<Result<Option<String>, String>>,
    ) -> SessionInboundMessage {
        use crate::bridge::ProjectAction::*;
        let id = new_request_id();
        let request = match action {
            Rename(name) => paseo_client::project_rename_request(&id, &project_id, name),
            SetIcon(source) => paseo_client::project_icon_set_request(&id, &project_id, source),
            GetIcon => paseo_client::project_icon_get_request(&id, &project_id),
        };
        self.project_actions
            .insert(id, PendingProjectAction { project_id, reply });
        request
    }

    pub(crate) fn finish_project_action(&mut self, message: &SessionOutboundMessage) -> bool {
        use SessionOutboundMessage::*;
        let (id, project, accepted, error, data) = match message {
            ProjectRenameResponse { payload: p } => (
                &p.request_id,
                &p.project_id,
                p.accepted,
                p.error.as_option(),
                None,
            ),
            ProjectIconSetResponse { payload: p } => (
                &p.request_id,
                &p.project_id,
                p.accepted,
                p.error.as_option(),
                None,
            ),
            ProjectIconGetResponse { payload: p } => (
                &p.request_id,
                &p.project_id,
                true,
                p.error.as_option(),
                p.icon.as_option().map(|icon| icon.data.clone()),
            ),
            _ => return false,
        };
        if let Some(target) = self.project_actions.remove(id) {
            target.reply.send(if let Some(error) = error {
                Err(error.clone())
            } else if !accepted || project != &target.project_id {
                Err(tr(self.lang.get(), "プロジェクトの操作に失敗しました").into())
            } else {
                Ok(data)
            });
        }
        true
    }

    pub(crate) fn remove_project_request(
        &mut self,
        project_id: String,
        force: bool,
        reply: ProjectReply<Result<(), RemoveProjectError>>,
    ) -> SessionInboundMessage {
        let id = new_request_id();
        let request = paseo_client::project_remove_request(&id, &project_id, force);
        self.project_removals
            .insert(id, ProjectRemoval { project_id, reply });
        request
    }

    pub(crate) fn reject_project_request(&mut self, error: &paseo_client::ClientError) -> bool {
        use paseo_client::ClientError;
        let (ClientError::Rpc {
            request_id,
            message,
            ..
        }
        | ClientError::InvalidResponse {
            request_id,
            message,
            ..
        }) = error
        else {
            return false;
        };
        if let Some(reply) = self.add_projects.remove(request_id) {
            reply.send(Err(message.clone()));
            return true;
        }
        if let Some(target) = self.project_actions.remove(request_id) {
            target.reply.send(Err(message.clone()));
            return true;
        }
        let Some(target) = self.project_removals.remove(request_id) else {
            return false;
        };
        target.reply.send(Err(message.clone().into()));
        true
    }

    pub(crate) fn finish_project_remove(
        &mut self,
        response: &paseo_protocol::ProjectRemoveResponsePayload,
    ) -> Option<String> {
        let target = self.project_removals.remove(&response.request_id)?;
        let result = RemoveProjectError::response(
            response,
            &target.project_id,
            tr(self.lang.get(), "プロジェクトの削除に失敗しました"),
        );
        let removed = result.is_ok();
        target.reply.send(result);
        removed.then_some(target.project_id)
    }

    pub(crate) fn select_checkout(&mut self, workspace: Option<&WorkspaceDescriptor>) {
        let selected = workspace
            .filter(|ws| {
                ws.workspace_kind != paseo_protocol::workspace::WorkspaceKind::Directory
                    || ws.project_kind.as_option()
                        == Some(&paseo_protocol::workspace::ProjectKind::Git)
            })
            .map(|ws| (ws.id.clone(), ws.workspace_directory.clone()));
        if selected != self.selected_checkout {
            self.selected_checkout = selected;
            self.refresh_checkout = self.selected_checkout.as_ref().map(|(_, cwd)| cwd.clone());
        }
    }

    pub(crate) fn checkout_request(&mut self) -> Option<(String, String)> {
        // A selection change must not replace a pending post-commit read.
        let cwd = self
            .commits_awaiting_status
            .keys()
            .find(|cwd| !self.checkout_reads.contains_key(*cwd))
            .or(self.refresh_checkout.as_ref())?
            .clone();
        if self.checkout_reads.contains_key(&cwd) {
            return None;
        }
        if self.refresh_checkout.as_ref() == Some(&cwd) {
            self.refresh_checkout = None;
        }
        let id = new_request_id();
        self.checkout_reads.insert(cwd.clone(), id.clone());
        Some((cwd, id))
    }

    pub(crate) fn checkout_status<'a>(
        &mut self,
        message: &'a SessionOutboundMessage,
    ) -> Option<&'a CheckoutStatusPayload> {
        match message {
            SessionOutboundMessage::CheckoutStatusResponse { payload }
                if self.checkout_reads.get(&payload.cwd) == Some(&payload.request_id) =>
            {
                self.checkout_reads.remove(&payload.cwd);
                (self.refresh_checkout.as_ref() != Some(&payload.cwd)
                    || self.commits_awaiting_status.contains_key(&payload.cwd))
                .then_some(payload)
            }
            SessionOutboundMessage::CheckoutStatusUpdate { payload } => Some(&payload.status),
            _ => None,
        }
    }

    pub(crate) fn finish_commit(&mut self, cwd: &str) -> Vec<BridgeEvent> {
        self.commits_awaiting_status
            .remove(cwd)
            .unwrap_or_default()
            .into_iter()
            .map(|workspace_id| BridgeEvent::GitActionFinished {
                workspace_id,
                action: GitAction::Commit,
                error: None,
            })
            .collect()
    }

    pub(crate) fn checkout_rejected(&mut self, request_id: &str) -> Vec<BridgeEvent> {
        let Some(cwd) = self
            .checkout_reads
            .iter()
            .find(|(_, id)| *id == request_id)
            .map(|(cwd, _)| cwd.clone())
        else {
            return Vec::new();
        };
        self.checkout_reads.remove(&cwd);
        self.finish_commit(&cwd)
    }

    fn track(&mut self, request_id: String, pending: Pending) {
        self.pending.insert(request_id, pending);
    }

    /// Whether a usage read is already in flight.
    pub(crate) fn usage_pending(&self) -> bool {
        self.pending
            .values()
            .any(|pending| *pending == Pending::Usage)
    }

    pub(crate) fn action_request(&mut self, action: WorkspaceAction) -> SessionInboundMessage {
        let request_id = new_request_id();
        let message = action.request(&request_id);
        self.track(request_id, Pending::Action(action));
        message
    }

    pub(crate) fn pin_request(
        &mut self,
        workspace_id: String,
        pinned: bool,
    ) -> SessionInboundMessage {
        let request_id = new_request_id();
        let message = workspace_pin_set_request(&request_id, &workspace_id, pinned);
        self.track(request_id, Pending::Pin { workspace_id });
        message
    }

    /// Upstream's "local" new workspace: a directory workspace of the project root.
    pub(crate) fn create_workspace_request(
        &mut self,
        project_id: Option<String>,
        path: String,
    ) -> SessionInboundMessage {
        let request_id = new_request_id();
        let message =
            SessionInboundMessage::WorkspaceCreate(Box::new(WorkspaceCreateRequestPayload {
                workspace_id: None,
                agent: None,
                subscribe: None,
                request_id: request_id.clone(),
                idempotency_key: Some(new_request_id()),
                title: None,
                metadata: None,
                first_agent_context: None,
                internal: None,
                background: None,
                caller_agent_id: None,
                source: WorkspaceCreateSource::Directory { path, project_id },
            }));
        self.track(request_id, Pending::CreateWorkspace);
        message
    }

    fn history_response(
        &mut self,
        id: &str,
        entries: &[AgentDirectoryResponseEntry],
        page: &paseo_protocol::AgentPageInfo,
    ) -> Option<BridgeEvent> {
        if self.pending.get(id) != Some(&Pending::History) {
            return None;
        }
        self.pending.remove(id);
        Some(BridgeEvent::History {
            request_id: id.to_owned(),
            entries: history_entries(entries, self.lang.get()),
            next: page
                .next_cursor
                .as_option()
                .filter(|s| page.has_more && !s.is_empty())
                .cloned(),
        })
    }

    pub(crate) fn history_request(
        &mut self,
        query: HistoryQuery,
        search_supported: bool,
    ) -> SessionInboundMessage {
        let payload = history_payload(query);
        self.track(payload.request_id.clone(), Pending::History);
        if search_supported {
            return SessionInboundMessage::FetchAgentHistory(payload);
        }
        SessionInboundMessage::FetchAgents(Box::new(paseo_protocol::FetchAgentsRequestPayload {
            request_id: payload.request_id,
            scope: None,
            include_background: None,
            filter: Some(payload.filter.unwrap_or(AgentDirectoryFilter {
                query: None,
                workspace_id: None,
                cwd: None,
                labels: None,
                project_keys: None,
                statuses: None,
                include_archived: Some(true),
                archived_only: None,
                exclude_subagents: None,
                requires_attention: None,
                thinking_option_id: Default::default(),
                include_internal: None,
                include_background: None,
            })),
            order: None,
            sort: payload.sort,
            page: payload.page,
            subscribe: None,
            sync: None,
        }))
    }

    pub(crate) fn refresh_request(
        &mut self,
        request_id: String,
        agent_id: String,
    ) -> SessionInboundMessage {
        self.track(request_id.clone(), Pending::Refresh(agent_id.clone()));
        SessionInboundMessage::RefreshAgent(Box::new(paseo_protocol::RefreshAgentRequestPayload {
            request_id,
            agent_id,
        }))
    }

    pub(crate) fn usage_request(&mut self, force_refresh: bool) -> SessionInboundMessage {
        let request_id = new_request_id();
        let message = if self.legacy_usage {
            // Released hosts serve a cached list with no force-refresh option.
            provider_usage_list_request(&request_id)
        } else {
            usage_list_reports_request(&request_id, force_refresh.then_some(true))
        };
        self.track(request_id, Pending::Usage);
        message
    }

    /// Reads the usage of the account `agent` runs under. Only for hosts with usage sources.
    pub(crate) fn agent_usage_request(
        &mut self,
        agent: AgentRef,
        request_id: u64,
        force_refresh: bool,
    ) -> SessionInboundMessage {
        let wire_id = new_request_id();
        let message =
            agent_usage_reports_request(&wire_id, &agent.agent_id, force_refresh.then_some(true));
        self.track(wire_id, Pending::AgentUsage { agent, request_id });
        message
    }

    pub(crate) fn git_request(
        &mut self,
        workspace_id: String,
        cwd: String,
        request: GitRequest,
    ) -> SessionInboundMessage {
        let request_id = new_request_id();
        let action = request.action();
        let message = match request {
            GitRequest::Branches(reply) => {
                self.track(
                    request_id.clone(),
                    Pending::Branches {
                        workspace_id,
                        reply,
                    },
                );
                return paseo_client::branch_suggestions_request(
                    &request_id,
                    &cwd,
                    None,
                    Some(paseo_protocol::PageLimit::new(200).unwrap()),
                    None,
                );
            }
            GitRequest::SwitchBranch { branch, .. } => {
                paseo_client::checkout_switch_branch_request(&request_id, &cwd, &branch)
            }
            GitRequest::StashSave(source) => {
                paseo_client::stash_save_request(&request_id, &cwd, Some(source))
            }
            GitRequest::StashPop(index) => {
                paseo_client::stash_pop_request(&request_id, &cwd, index)
            }
            GitRequest::CreatePr => SessionInboundMessage::CheckoutPrCreate(Box::new(
                paseo_protocol::checkout::CheckoutPrCreateRequestPayload {
                    cwd: cwd.clone(),
                    request_id: request_id.clone(),
                    title: None,
                    body: None,
                    base_ref: None,
                },
            )),
            GitRequest::MergePr(merge_method) => SessionInboundMessage::CheckoutPrMerge(Box::new(
                paseo_protocol::checkout::CheckoutPrMergeRequestPayload {
                    cwd: cwd.clone(),
                    request_id: request_id.clone(),
                    merge_method,
                },
            )),
            GitRequest::Commit => checkout_commit_request(&request_id, &cwd, None, Some(true)),
            GitRequest::MergeLocally(base) => checkout_merge_request(
                &request_id,
                &cwd,
                Some(base),
                Some(CheckoutMergeStrategy::Merge),
                Some(true),
            ),
            GitRequest::UpdateFromBase(base) => {
                checkout_merge_from_base_request(&request_id, &cwd, Some(base), Some(true))
            }
            GitRequest::SetBase(base) => {
                paseo_client::workspace_base_branch_set_request(&request_id, &workspace_id, &base)
            }
            GitRequest::Refresh => checkout_refresh_request(&request_id, &cwd),
            // Upstream `pullAndPush` pulls first and pushes only after the pull succeeded.
            GitRequest::Pull | GitRequest::PullAndPush => checkout_pull_request(&request_id, &cwd),
            GitRequest::Push => checkout_push_request(&request_id, &cwd),
        };
        self.track(
            request_id,
            Pending::Git {
                workspace_id,
                action,
                cwd,
                pushing: false,
            },
        );
        message
    }

    /// Reads a frame. `None` when it is not a reply to a sidebar request or a usage push.
    pub(crate) fn observe(&mut self, message: &SessionOutboundMessage) -> Option<SidebarObserved> {
        if let Some(observed) = self
            .labels
            .as_mut()
            .and_then(|labels| labels.observe(message))
        {
            return Some(observed);
        }
        let mut observed = SidebarObserved::default();
        if let Some(id) = WorkspaceAction::response_id(message) {
            let Some(Pending::Action(action)) = self.pending.remove(id) else {
                return None;
            };
            observed
                .events
                .push(action.finish(Ok(message), self.lang.get()));
            return Some(observed);
        }
        match message {
            SessionOutboundMessage::WorkspacePinSetResponse { payload } => {
                let Some(Pending::Pin { workspace_id }) = self.pending.remove(&payload.request_id)
                else {
                    return None;
                };
                observed.events.push(BridgeEvent::WorkspacePinFinished {
                    workspace_id,
                    error: payload.error.as_option().cloned(),
                });
            }
            SessionOutboundMessage::WorkspaceCreateResponse { payload } => {
                if self.pending.remove(&payload.request_id) != Some(Pending::CreateWorkspace) {
                    return None;
                }
                match (payload.workspace.as_option(), payload.error.as_option()) {
                    (_, Some(error)) => observed.events.push(BridgeEvent::WorkspaceCreateFailed {
                        message: error.clone(),
                    }),
                    (Some(workspace), None) => {
                        observed.created_workspace = Some((**workspace).clone());
                        observed.events.push(BridgeEvent::WorkspaceCreated {
                            workspace_id: workspace.id.clone(),
                        });
                    }
                    (None, None) => observed.events.push(BridgeEvent::WorkspaceCreateFailed {
                        message: tr(
                            self.lang.get(),
                            "デーモンがワークスペースを作成しませんでした",
                        )
                        .to_owned(),
                    }),
                }
            }
            SessionOutboundMessage::FetchAgentsResponse { payload } => {
                observed.events.push(self.history_response(
                    &payload.request_id,
                    &payload.entries,
                    &payload.page_info,
                )?);
            }
            SessionOutboundMessage::FetchAgentHistoryResponse { payload } => {
                observed.events.push(self.history_response(
                    &payload.request_id,
                    &payload.entries,
                    &payload.page_info,
                )?);
            }
            SessionOutboundMessage::ProviderUsageListResponse { payload } if self.legacy_usage => {
                if self.pending.remove(&payload.request_id) != Some(Pending::Usage) {
                    return None;
                }
                let mut listed = BTreeSet::new();
                for provider in &payload.providers {
                    listed.insert(provider.provider_id.clone());
                    self.upsert_usage(legacy_usage_report(provider, &payload.fetched_at));
                }
                observed.events.push(self.settle_usage(listed));
            }
            SessionOutboundMessage::UsageListReportsUpdate { payload } if !self.legacy_usage => {
                match self.pending.get(&payload.request_id)? {
                    Pending::Usage => {}
                    Pending::AgentUsage { agent, request_id } => {
                        self.agent_reports.insert(payload.report.id.clone());
                        observed.events.push(BridgeEvent::AgentUsageReport {
                            agent: agent.clone(),
                            request_id: *request_id,
                            report: payload.report.clone(),
                        });
                        return Some(observed);
                    }
                    _ => return None,
                }
                self.usage_listed
                    .entry(payload.request_id.clone())
                    .or_default()
                    .insert(payload.report.id.clone());
                self.upsert_usage((*payload.report).clone());
                observed.events.push(self.usage_event());
            }
            SessionOutboundMessage::UsageListReportsResponse { payload } if !self.legacy_usage => {
                match self.pending.remove(&payload.request_id)? {
                    Pending::Usage => {}
                    Pending::AgentUsage { agent, request_id } => {
                        observed.events.push(BridgeEvent::AgentUsageFinished {
                            agent,
                            request_id,
                            error: payload.error.as_option().cloned(),
                        });
                        return Some(observed);
                    }
                    _ => return None,
                }
                let listed = self
                    .usage_listed
                    .remove(&payload.request_id)
                    .unwrap_or_default();
                observed.events.push(match payload.error.as_option() {
                    Some(error) => BridgeEvent::UsageFailed {
                        message: error.clone(),
                    },
                    None => self.settle_usage(listed),
                });
            }
            SessionOutboundMessage::OtherStatus { payload }
                if payload.status == "agent_refreshed" =>
            {
                let id = payload.str_field("requestId")?;
                let Pending::Refresh(agent) = self.pending.get(id)? else {
                    return None;
                };
                if payload.str_field("agentId")? != agent {
                    return None;
                }
                self.pending.remove(id);
                observed.events.push(BridgeEvent::HistoryRefreshed {
                    request_id: id.to_owned(),
                });
            }
            SessionOutboundMessage::OtherStatus { payload } => {
                // A push this client cannot read changes nothing it shows.
                if let Ok(report) = payload.usage_report()? {
                    if self.agent_reports.contains(&report.id) {
                        observed.events.push(BridgeEvent::AgentUsagePushed {
                            report: Box::new(report.clone()),
                        });
                    }
                    if self.apply_pushed_usage(report) {
                        observed.events.push(self.usage_event());
                    }
                }
            }
            SessionOutboundMessage::BranchSuggestionsResponse { payload } => {
                let Pending::Branches {
                    workspace_id,
                    reply,
                } = self.pending.remove(&payload.request_id)?
                else {
                    return None;
                };
                let _ = reply.set(match payload.error.as_option() {
                    Some(error) => Err(error.clone()),
                    None => Ok(payload.branches.clone()),
                });
                observed.events.push(BridgeEvent::GitActionFinished {
                    workspace_id,
                    action: GitAction::Branch(BranchStep::Suggestions),
                    error: None,
                });
            }
            SessionOutboundMessage::CheckoutSwitchBranchResponse { payload } => {
                let Pending::Git {
                    workspace_id,
                    action,
                    cwd,
                    ..
                } = self.pending.remove(&payload.request_id)?
                else {
                    return None;
                };
                if payload.success {
                    self.refresh_checkout = Some(cwd.clone());
                    if action == GitAction::Branch(BranchStep::Switch) {
                        let id = new_request_id();
                        observed.follow_up =
                            Some(paseo_client::stash_list_request(&id, &cwd, Some(true)));
                        self.track(
                            id,
                            Pending::Stashes {
                                workspace_id,
                                target: payload.branch.clone(),
                            },
                        );
                        return Some(observed);
                    }
                }
                let error = (!payload.success).then(|| {
                    payload
                        .error
                        .as_option()
                        .map(|e| e.message.clone())
                        .unwrap_or_else(|| tr(self.lang.get(), action.failure_title()).to_owned())
                });
                observed.events.push(BridgeEvent::GitActionFinished {
                    workspace_id,
                    action,
                    error,
                });
            }
            SessionOutboundMessage::StashListResponse { payload } => {
                let Pending::Stashes {
                    workspace_id,
                    target,
                } = self.pending.remove(&payload.request_id)?
                else {
                    return None;
                };
                // The daemon parses paseo-auto-stash: <branch> and preserves the Git stash index.
                let step = payload
                    .entries
                    .iter()
                    .find(|entry| entry.is_paseo && entry.branch.as_option() == Some(&target))
                    .map_or(BranchStep::Switch, |entry| BranchStep::Restore(entry.index));
                observed.events.push(BridgeEvent::GitActionFinished {
                    workspace_id,
                    action: GitAction::Branch(step),
                    error: None,
                });
            }
            SessionOutboundMessage::WorkspaceBaseBranchSetResponse { payload } => {
                let Pending::Git {
                    workspace_id,
                    action,
                    cwd,
                    ..
                } = self.pending.remove(&payload.request_id)?
                else {
                    return None;
                };
                let error =
                    if payload.accepted {
                        self.checkout_reads.remove(&cwd);
                        self.refresh_checkout = Some(cwd);
                        None
                    } else {
                        Some(payload.error.as_option().cloned().unwrap_or_else(|| {
                            tr(self.lang.get(), action.failure_title()).to_owned()
                        }))
                    };
                observed.events.push(BridgeEvent::GitActionFinished {
                    workspace_id,
                    action,
                    error,
                });
            }
            SessionOutboundMessage::CheckoutPrCreateResponse { payload } => {
                let Pending::Git {
                    workspace_id,
                    action,
                    cwd,
                    ..
                } = self.pending.remove(&payload.request_id)?
                else {
                    return None;
                };
                self.refresh_checkout = Some(cwd);
                observed.events.push(BridgeEvent::GitActionFinished {
                    workspace_id,
                    action,
                    error: payload.error.as_option().map(|e| e.message.clone()),
                });
            }
            SessionOutboundMessage::StashSaveResponse { payload }
            | SessionOutboundMessage::StashPopResponse { payload }
            | SessionOutboundMessage::CheckoutPrMergeResponse { payload }
            | SessionOutboundMessage::CheckoutRefreshResponse { payload }
            | SessionOutboundMessage::CheckoutMergeResponse { payload }
            | SessionOutboundMessage::CheckoutMergeFromBaseResponse { payload }
            | SessionOutboundMessage::CheckoutCommitResponse { payload }
            | SessionOutboundMessage::CheckoutPullResponse { payload }
            | SessionOutboundMessage::CheckoutPushResponse { payload } => {
                let Some(Pending::Git {
                    workspace_id,
                    action,
                    cwd,
                    pushing,
                }) = self.pending.remove(&payload.request_id)
                else {
                    return None;
                };
                if payload.success && action == GitAction::PullAndPush && !pushing {
                    let request_id = new_request_id();
                    observed.follow_up = Some(checkout_push_request(&request_id, &cwd));
                    self.track(
                        request_id,
                        Pending::Git {
                            workspace_id,
                            action,
                            cwd,
                            pushing: true,
                        },
                    );
                    return Some(observed);
                }
                let error = (!payload.success).then(|| {
                    payload
                        .error
                        .as_option()
                        .map(|error| error.message.clone())
                        .unwrap_or_else(|| {
                            let lang = self.lang.get();
                            if matches!(action, GitAction::MergePr(_)) {
                                tr(lang, "PRのマージに失敗しました。").to_owned()
                            } else {
                                trf(lang, "{0}に失敗しました", &[tr(lang, action.label())])
                            }
                        })
                });
                if payload.success && action == GitAction::Commit {
                    // Ignore any read started before the commit completed.
                    self.checkout_reads.remove(&cwd);
                    self.commits_awaiting_status
                        .entry(cwd)
                        .or_default()
                        .push(workspace_id);
                    return Some(observed);
                }
                self.refresh_checkout = Some(cwd);
                observed.events.push(BridgeEvent::GitActionFinished {
                    workspace_id,
                    action,
                    error,
                });
            }
            _ => return None,
        }
        Some(observed)
    }

    /// An `rpc_error` answering a sidebar request. `None` when the request is not one of them.
    pub(crate) fn reject(&mut self, request_id: &str, message: String) -> Option<BridgeEvent> {
        if let Some(event) = self
            .labels
            .as_mut()
            .and_then(|labels| labels.reject(request_id, &message))
        {
            return Some(event);
        }
        Some(match self.pending.remove(request_id)? {
            Pending::Branches {
                workspace_id,
                reply,
            } => {
                let _ = reply.set(Err(message));
                BridgeEvent::GitActionFinished {
                    workspace_id,
                    action: GitAction::Branch(BranchStep::Suggestions),
                    error: None,
                }
            }
            // A failed lookup does not undo a successful switch.
            Pending::Stashes { workspace_id, .. } => BridgeEvent::GitActionFinished {
                workspace_id,
                action: GitAction::Branch(BranchStep::Switch),
                error: None,
            },
            Pending::Action(action) => {
                if matches!(action, WorkspaceAction::Label { .. })
                    && let Some(labels) = &mut self.labels
                {
                    labels.refresh();
                }
                action.reject(message, self.lang.get())
            }
            Pending::Pin { workspace_id } => BridgeEvent::WorkspacePinFinished {
                workspace_id,
                error: Some(message),
            },
            Pending::CreateWorkspace => BridgeEvent::WorkspaceCreateFailed { message },
            Pending::History | Pending::Refresh(_) => BridgeEvent::HistoryFailed {
                request_id: request_id.to_owned(),
                message,
            },
            Pending::Usage => {
                self.usage_listed.remove(request_id);
                BridgeEvent::UsageFailed { message }
            }
            Pending::AgentUsage { agent, request_id } => BridgeEvent::AgentUsageFinished {
                agent,
                request_id,
                error: Some(message),
            },
            Pending::Git {
                workspace_id,
                action,
                cwd,
                ..
            } => {
                self.refresh_checkout = Some(cwd);
                BridgeEvent::GitActionFinished {
                    workspace_id,
                    action,
                    error: Some(message),
                }
            }
        })
    }

    /// A completed list drops reports the host no longer has (logout or account change).
    fn settle_usage(&mut self, listed: BTreeSet<String>) -> BridgeEvent {
        self.usage.retain(|report| listed.contains(&report.id));
        self.usage_event()
    }

    /// Upstream `upsertReport`: a streamed report replaces its shown copy unless that copy
    /// was fetched later (a push that landed while the list streamed), or is appended.
    fn upsert_usage(&mut self, report: UsageReportEntry) {
        match self
            .usage
            .iter_mut()
            .find(|existing| existing.id == report.id)
        {
            Some(existing) => {
                if arrives_later(existing, &report) {
                    *existing = report;
                }
            }
            None => self.usage.push(report),
        }
    }

    /// Upstream `applyPushedReport`: a pushed report replaces only a shown copy fetched no
    /// later than it, keeping that copy's `defaultEnabled` hint (the push carries usage only).
    /// A report that is not shown (an account the last list no longer had) stays hidden.
    /// Whether anything changed.
    fn apply_pushed_usage(&mut self, mut pushed: UsageReportEntry) -> bool {
        let Some(shown) = self
            .usage
            .iter_mut()
            .find(|existing| existing.id == pushed.id)
        else {
            return false;
        };
        if shown.default_enabled.is_some() {
            pushed.default_enabled = shown.default_enabled;
        }
        if !arrives_later(shown, &pushed) {
            return false;
        }
        *shown = pushed;
        true
    }

    fn usage_event(&self) -> BridgeEvent {
        let lang = self.lang.get();
        BridgeEvent::UsageReports {
            reports: self
                .usage
                .iter()
                .map(|entry| usage_report_view(entry, lang))
                .collect(),
        }
    }
}

/// Upstream `laterFetched`: whether `arriving` replaces `shown`. A copy fetched earlier than
/// the shown one loses; ties and unreadable times go to the arriving copy, like `Date.parse`
/// comparisons in upstream.
fn arrives_later(shown: &UsageReportEntry, arriving: &UsageReportEntry) -> bool {
    match (
        crate::sidebar_model::iso_millis(&shown.fetched_at),
        crate::sidebar_model::iso_millis(&arriving.fetched_at),
    ) {
        (Some(shown_at), Some(arriving_at)) => shown_at <= arriving_at,
        _ => true,
    }
}

/// The host's projects as upstream's directory holds them: every listed project (`project.list`,
/// `emptyProjects`), plus a project derived from each workspace whose project was not listed
/// (upstream `legacyProjectDescriptorFromWorkspace`, without a `projectKey`), each with
/// upstream's view key.
pub(crate) fn project_infos<'a>(
    server_id: &str,
    listed: impl IntoIterator<Item = &'a WorkspaceProjectDescriptor>,
    workspaces: impl IntoIterator<Item = &'a WorkspaceDescriptor>,
) -> Vec<ProjectInfo> {
    let mut projects: Vec<(ProjectInfo, Option<&str>)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for project in listed {
        if seen.insert(project.project_id.as_str()) {
            projects.push((
                ProjectInfo {
                    id: project.project_id.clone(),
                    name: custom_or(&project.project_custom_name, &project.project_display_name),
                    root_path: project.project_root_path.clone(),
                    view_key: String::new(),
                    non_git: project.project_kind != paseo_protocol::ProjectKind::Git,
                },
                project.project_key.as_deref(),
            ));
        }
    }
    for workspace in workspaces {
        if let Some(id) = workspace.project_id.as_option()
            && seen.insert(id)
        {
            projects.push((
                ProjectInfo {
                    id: id.clone(),
                    name: custom_or(
                        &workspace.project_custom_name,
                        workspace.project_display_name.or_empty(),
                    ),
                    root_path: workspace.project_root_path.or_empty().to_owned(),
                    view_key: String::new(),
                    non_git: false,
                },
                None,
            ));
        }
    }
    let keys = crate::sidebar_model::project_view_keys(
        server_id,
        projects
            .iter()
            .map(|(project, key)| (project.id.as_str(), *key)),
    );
    projects
        .iter()
        .zip(keys)
        .map(|((project, _), view_key)| ProjectInfo {
            view_key,
            ..project.clone()
        })
        .collect()
}

pub(crate) fn custom_or(custom: &OptionalNullable<String>, display: &str) -> String {
    custom
        .as_value()
        .filter(|name| !name.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| display.to_owned())
}

fn wire_tone(tone: &WireTone) -> Option<UsageTone> {
    match tone {
        WireTone::Warning => Some(UsageTone::Warning),
        WireTone::Danger => Some(UsageTone::Danger),
        WireTone::Default | WireTone::Ok => Some(UsageTone::Default),
        WireTone::Other(_) => None,
    }
}

fn problem_text(problem: &UsageProblem, lang: Lang) -> String {
    match problem {
        UsageProblem::Expired { .. } => tr(lang, "ログインの有効期限が切れています").to_owned(),
        UsageProblem::Rejected { status, .. } => trf(
            lang,
            "ログインが拒否されました ({0})",
            &[&status.to_string()],
        ),
        UsageProblem::NoQuota { detail } => detail.clone(),
    }
}

fn legacy_usage_report(provider: &ProviderUsage, fetched_at: &str) -> UsageReportEntry {
    let error = || provider.error.as_value().cloned().unwrap_or_default();
    let report = match provider.status {
        ProviderUsageStatus::Available => UsageEntryReport::Available(AvailableUsageReport {
            plan_label: provider.plan_label.as_option().cloned(),
            observed_at: None,
            windows: provider.windows.clone(),
            balances: provider.balances.clone(),
            details: provider.details.clone(),
        }),
        ProviderUsageStatus::Error => UsageEntryReport::Error(UsageErrorReport {
            error: error(),
            retry_at: None,
        }),
        ProviderUsageStatus::Unavailable => UsageEntryReport::Unavailable {
            problem: UsageProblem::NoQuota { detail: error() },
        },
    };
    UsageReportEntry {
        id: provider.provider_id.clone(),
        source_id: provider.provider_id.clone(),
        source_label: provider.display_name.clone(),
        account: UsageAccount { label: None },
        fetched_at: provider
            .fetched_at
            .as_value()
            .cloned()
            .unwrap_or_else(|| fetched_at.to_owned()),
        icon: None, // Desktop selects the glyph by source id.
        default_enabled: None,
        refresh: None,
        report,
        successful_at: None,
        refresh_deferred: None,
        last_successful: None,
        login_errors: None,
    }
}

/// The UI's view of one usage report: the latest available windows, or those of the last
/// successful read when the latest failed (upstream `resolveUsageSnapshot`).
pub(crate) fn usage_report_view(entry: &UsageReportEntry, lang: Lang) -> UsageReportView {
    let (report, problem, has_error) = match &entry.report {
        UsageEntryReport::Available(report) => (Some(report), None, false),
        UsageEntryReport::Error(error) => (
            entry
                .last_successful
                .as_ref()
                .map(|last| &last.report.report),
            Some(error.error.clone()),
            true,
        ),
        UsageEntryReport::Unavailable { problem } => (
            entry
                .last_successful
                .as_ref()
                .map(|last| &last.report.report),
            Some(problem_text(problem, lang)),
            false,
        ),
        UsageEntryReport::NotFetched => (None, None, false),
    };
    let windows = report
        .map(|report| {
            report
                .windows
                .iter()
                .map(|window| UsageWindowView {
                    source_id: entry.source_id.clone(),
                    remaining_pct: window.remaining_pct.as_value().copied(),
                    id: window.id.clone(),
                    label: window.label.clone(),
                    short_label: window.short_label.clone(),
                    summary: window.summary.unwrap_or(false),
                    used_pct: window.used_pct.as_value().copied().or_else(|| {
                        window
                            .remaining_pct
                            .as_value()
                            .map(|remaining| 100.0 - remaining)
                    }),
                    tone: window.tone.as_ref().and_then(wire_tone),
                    resets_at: window.resets_at.as_value().cloned(),
                })
                .collect()
        })
        .unwrap_or_default();
    UsageReportView {
        default_enabled: entry.default_enabled,
        id: entry.id.clone(),
        source_id: entry.source_id.clone(),
        source_label: entry.source_label.clone(),
        account_label: entry.account.label.clone(),
        plan_label: report.and_then(|report| report.plan_label.clone()),
        icon: entry.icon.clone(),
        glyph: if entry.source_id.is_empty() {
            UsageGlyph::Generic
        } else {
            UsageGlyph::Provider(entry.source_id.clone())
        },
        windows,
        balances: report
            .and_then(|r| r.balances.as_deref())
            .unwrap_or_default()
            .iter()
            .map(|b| UsageBalanceView {
                id: b.id.clone(),
                label: b.label.clone(),
                short_label: b.short_label.clone(),
                used: b.used.as_value().copied(),
                remaining: b.remaining.as_value().copied(),
                limit: b.limit.as_value().copied(),
                unit: b.unit.clone(),
                resets_at: b.resets_at.as_value().cloned(),
                tone: b.tone.as_ref().and_then(wire_tone),
            })
            .collect(),
        details: report
            .and_then(|r| r.details.as_deref())
            .unwrap_or_default()
            .iter()
            .map(|d| UsageDetailView {
                id: d.id.clone(),
                label: d.label.clone(),
                value: d.value.clone(),
                tone: d.tone.as_ref().and_then(wire_tone),
            })
            .collect(),
        problem,
        has_error,
    }
}

impl GitPr {
    fn writes_unsupported(forge: &str, caps: Option<&BTreeMap<String, bool>>) -> bool {
        caps.and_then(|writes| writes.get(forge)) == Some(&false)
    }

    pub(crate) fn from_status_with_writes(
        payload: &CheckoutPrStatusPayload,
        caps: Option<&BTreeMap<String, bool>>,
    ) -> Self {
        use PrMethod::*;
        use paseo_protocol::forge::{CheckoutPrGithubStatus, PullRequestMergeable};
        let mut pr = Self {
            enabled: payload.github_features_enabled,
            read_only: Self::writes_unsupported(&payload.forge, caps),
            ..Default::default()
        };
        let Some(status) = payload.status.as_option() else {
            return pr;
        };
        pr.url = (!status.url.is_empty()).then(|| status.url.clone());
        if status.state != PullRequestState::Open
            || status.is_draft
            || status.is_merged
            || status.mergeable == PullRequestMergeable::Conflicting
        {
            return pr;
        }
        let facts = status.forge_specific.as_value();
        let forge = facts.and_then(|f| f["forge"].as_str());
        let github = match facts {
            Some(f) if forge == Some("github") => {
                serde_json::from_value::<CheckoutPrGithubStatus>(f.clone()).ok()
            }
            Some(_) => None,
            None => status.github.clone(),
        };
        if let Some(gh) = github {
            if matches!(
                gh.merge_state_status.as_deref(),
                Some("CLEAN" | "HAS_HOOKS")
            ) && gh.auto_merge_request.is_none()
                && !gh.is_merge_queue_enabled
                && !gh.is_in_merge_queue
            {
                let repo = gh.repository;
                pr.methods
                    .extend(repo.squash_merge_allowed.then_some(Squash));
                pr.methods
                    .extend(repo.merge_commit_allowed.then_some(Merge));
                pr.methods
                    .extend(repo.rebase_merge_allowed.then_some(Rebase));
                pr.preferred = match repo.viewer_default_merge_method.as_deref() {
                    Some("SQUASH") => Some(Squash),
                    Some("MERGE") => Some(Merge),
                    Some("REBASE") => Some(Rebase),
                    _ => None,
                };
            }
            return pr;
        }
        let ready = match (forge, facts) {
            (Some("gitlab"), Some(f)) => {
                let mergeable = match f["detailedMergeStatus"].as_str() {
                    Some(value) => value == "mergeable",
                    None => f["mergeStatus"] == "can_be_merged" && f["hasConflicts"] != true,
                };
                mergeable && f["mergeWhenPipelineSucceeds"] != true
            }
            (Some("gitea"), Some(f)) => f["mergeable"] == true && f["hasMerged"] != true,
            _ => {
                pr.requires_sync = true;
                status.mergeable == PullRequestMergeable::Mergeable
            }
        };
        if ready {
            pr.methods = vec![Squash, Merge, Rebase];
        }
        pr
    }
}

/// Per-connection PR reads. A negative reply also satisfies the read until the
/// checkout changes. An inline update supersedes any older request for this cwd.
#[derive(Default)]
pub(crate) struct SidebarPrs {
    pub(crate) pr_writes: Option<BTreeMap<String, bool>>,
    entries: BTreeMap<String, PrEntry>,
    queued: BTreeSet<String>,
}

#[derive(Default)]
struct PrEntry {
    hint: Option<PullRequestHint>,
    last_update: Option<CheckoutStatusPayload>,
    pending: Option<String>,
    actions: Option<GitPr>,
    loaded: bool,
}

fn descriptor_pr(workspace: &WorkspaceDescriptor) -> Option<&WorkspacePullRequest> {
    workspace.github_runtime.as_value()?.pull_request.as_value()
}

impl SidebarPrs {
    pub(crate) fn observe(&mut self, workspaces: &BTreeMap<String, WorkspaceDescriptor>) {
        let observed: BTreeSet<_> = workspaces
            .values()
            .filter(|ws| {
                ws.project_kind.as_option() == Some(&paseo_protocol::workspace::ProjectKind::Git)
                    || ws.workspace_kind != paseo_protocol::workspace::WorkspaceKind::Directory
            })
            .map(|ws| ws.workspace_directory.as_str())
            .collect();
        self.entries
            .retain(|cwd, _| observed.contains(cwd.as_str()));
        // Descriptor hints lack merge capabilities, even when a PR is known.
        for cwd in observed {
            let entry = self.entries.entry(cwd.to_owned()).or_default();
            if !entry.loaded && entry.pending.is_none() {
                self.queued.insert(cwd.to_owned());
            }
        }
    }

    pub(crate) fn refresh(&mut self, cwd: &str) {
        if let Some(entry) = self.entries.get_mut(cwd) {
            entry.pending = None;
            entry.loaded = false;
            self.queued.insert(cwd.to_owned());
        }
    }

    pub(crate) fn next_request(&mut self) -> Option<SessionInboundMessage> {
        while let Some(cwd) = self.queued.pop_first() {
            if let Some(entry) = self.entries.get_mut(&cwd)
                && !entry.loaded
                && entry.pending.is_none()
            {
                let id = new_request_id();
                entry.pending = Some(id.clone());
                return Some(paseo_client::checkout_pr_status_request(&id, &cwd));
            }
        }
        None
    }

    pub(crate) fn update(
        &mut self,
        update: &paseo_protocol::checkout::CheckoutStatusUpdatePayload,
    ) -> bool {
        let cwd = &update.status.cwd;
        let entry = self.entries.entry(cwd.clone()).or_default();
        let mut status = update.status.clone();
        status.request_id.clear();
        let changed = entry.last_update.as_ref() != Some(&status);
        entry.last_update = Some(status);
        if let Some(pr) = update.pr_status.as_ref().filter(|pr| pr.cwd == *cwd) {
            return entry.apply(pr, self.pr_writes.as_ref());
        }
        if changed {
            entry.pending = None;
            entry.loaded = !update.status.is_git;
            if !entry.loaded {
                self.queued.insert(cwd.clone());
            }
            let changed = entry.actions.take().is_some();
            return entry.hint.take().is_some() || changed;
        }
        false
    }

    pub(crate) fn reply(&mut self, pr: &CheckoutPrStatusPayload) -> bool {
        self.entries.get_mut(&pr.cwd).is_some_and(|entry| {
            entry.pending.as_ref() == Some(&pr.request_id)
                && entry.apply(pr, self.pr_writes.as_ref())
        })
    }

    pub(crate) fn project(&self, workspace: &WorkspaceDescriptor, facts: &mut DescriptorFacts) {
        if let Some(git) = &mut facts.git
            && let Some(actions) = self
                .entries
                .get(&workspace.workspace_directory)
                .and_then(|e| e.actions.as_ref())
        {
            git.pr.clone_from(actions);
        } else if let Some(git) = &mut facts.git
            && let Some(forge) = workspace.forge.as_deref()
        {
            git.pr.read_only = GitPr::writes_unsupported(forge, self.pr_writes.as_ref());
        }
        let read = self
            .entries
            .get(&workspace.workspace_directory)
            .and_then(|entry| entry.hint.as_ref());
        if descriptor_pr(workspace).is_none() {
            facts.pull_request = read.cloned();
        } else if let (Some(shown), Some(read)) = (&mut facts.pull_request, read)
            && shown.url == read.url
        {
            // Descriptors say nothing about what only one forge has.
            shown.details.approvals = read.details.approvals;
            shown.details.pipeline.clone_from(&read.details.pipeline);
        }
    }
}

impl PrEntry {
    fn apply(
        &mut self,
        pr: &CheckoutPrStatusPayload,
        caps: Option<&BTreeMap<String, bool>>,
    ) -> bool {
        self.pending = None;
        self.loaded = true;
        let hint = pr.status.as_option().and_then(checkout_pr_hint);
        let actions = GitPr::from_status_with_writes(pr, caps);
        let changed = self.hint != hint || self.actions.as_ref() != Some(&actions);
        self.actions = Some(actions);
        self.hint = hint;
        changed
    }
}

/// Upstream `selectPrHintFromStatus` over a descriptor's pull request.
pub(crate) fn pull_request_hint(pull_request: &WorkspacePullRequest) -> Option<PullRequestHint> {
    pr_hint(
        &pull_request.url,
        &pull_request.state,
        pull_request.is_merged,
        pull_request.is_draft.unwrap_or(false),
        pull_request.checks.as_deref().unwrap_or_default(),
        pull_request.checks_status.as_ref(),
        PullRequestDetails {
            title: pull_request.title.clone(),
            base: pull_request.base_ref_name.clone(),
            head: pull_request.head_ref_name.clone(),
            repo: pr_repo(&pull_request.repo_owner, &pull_request.repo_name),
            review: pr_review(&pull_request.review_decision),
            ..Default::default()
        },
    )
}

pub(crate) fn checkout_pr_hint(status: &CheckoutPrStatus) -> Option<PullRequestHint> {
    let (approvals, pipeline) = status
        .forge_specific
        .as_value()
        .filter(|facts| facts["forge"] == "gitlab")
        .map(gitlab_facts)
        .unwrap_or_default();
    pr_hint(
        &status.url,
        &status.state,
        status.is_merged,
        status.is_draft,
        &status.checks,
        status.checks_status.as_ref(),
        PullRequestDetails {
            title: status.title.clone(),
            base: status.base_ref_name.clone(),
            head: status.head_ref_name.clone(),
            repo: pr_repo(&status.repo_owner, &status.repo_name),
            review: pr_review(&status.review_decision),
            approvals,
            pipeline,
            ..Default::default()
        },
    )
}

/// Upstream `deriveGitlabApprovals` and `deriveGitlabPipelineSummary`.
fn gitlab_facts(facts: &serde_json::Value) -> (Option<(u64, u64)>, Option<PrPipeline>) {
    let count = |name: &str| facts[name].as_u64().unwrap_or_default();
    let text = |name: &str| facts[name].as_str().map(str::to_owned);
    let required = count("approvalsRequired");
    let pipeline = facts["pipelineId"].as_u64().map(|id| PrPipeline {
        id,
        status: text("pipelineStatus").unwrap_or_default(),
        url: text("pipelineUrl"),
    });
    (
        (required > 0).then(|| (count("approvalsGiven"), required)),
        pipeline,
    )
}

fn pr_repo(owner: &Option<String>, name: &Option<String>) -> Option<(String, String)> {
    let known = |part: &Option<String>| part.clone().filter(|part| !part.is_empty());
    known(owner).zip(known(name))
}

fn pr_review(decision: &OptionalNullable<PullRequestReviewDecision>) -> Option<PrReview> {
    match decision.as_value()? {
        PullRequestReviewDecision::Approved => Some(PrReview::Approved),
        PullRequestReviewDecision::ChangesRequested => Some(PrReview::ChangesRequested),
        PullRequestReviewDecision::Pending => Some(PrReview::Pending),
        PullRequestReviewDecision::Other(_) => None,
    }
}

/// `details` without its checks, which come from `checks`.
fn pr_hint(
    url: &str,
    state: &PullRequestState,
    merged: bool,
    draft: bool,
    checks: &[PullRequestCheck],
    checks_status: Option<&PullRequestChecksStatus>,
    mut details: PullRequestDetails,
) -> Option<PullRequestHint> {
    let number = pr_number_from_url(url)?;
    let state = if merged || *state == PullRequestState::Merged {
        PrState::Merged
    } else if *state == PullRequestState::Open {
        PrState::Open
    } else {
        PrState::Closed
    };
    let statuses: Vec<CheckStatus> = checks
        .iter()
        .map(|check| match check.status {
            PullRequestCheckStatus::Success => CheckStatus::Success,
            PullRequestCheckStatus::Failure => CheckStatus::Failure,
            PullRequestCheckStatus::Skipped => CheckStatus::Skipped,
            PullRequestCheckStatus::Cancelled => CheckStatus::Cancelled,
            PullRequestCheckStatus::Pending | PullRequestCheckStatus::Other(_) => {
                CheckStatus::Pending
            }
        })
        .collect();
    details.checks = checks
        .iter()
        .zip(&statuses)
        .map(|(check, status)| PrCheck {
            name: check.name.clone(),
            workflow: check.workflow.clone(),
            duration: check.duration.clone(),
            url: check.url.0.clone(),
            kind: CheckKind::new(*status, check.traits.as_deref().unwrap_or_default()),
            failed: *status == CheckStatus::Failure,
            check_run_id: check.check_run_id,
            workflow_run_id: check.workflow_run_id,
        })
        .collect();
    let checks_status = checks_status.and_then(|status| match status {
        PullRequestChecksStatus::None => Some(ChecksStatus::None),
        PullRequestChecksStatus::Pending => Some(ChecksStatus::Pending),
        PullRequestChecksStatus::Success => Some(ChecksStatus::Success),
        PullRequestChecksStatus::Failure => Some(ChecksStatus::Failure),
        PullRequestChecksStatus::Other(_) => None,
    });
    Some(PullRequestHint {
        number: Some(number),
        url: url.to_owned(),
        state,
        draft,
        checks: check_summary(&statuses, checks_status),
        checks_quarters: check_quarters(&statuses),
        details,
    })
}

fn status_bucket(status: WorkspaceStatus) -> StatusBucket {
    match status {
        WorkspaceStatus::NeedsInput => StatusBucket::NeedsInput,
        WorkspaceStatus::Failed => StatusBucket::Failed,
        WorkspaceStatus::Running => StatusBucket::Running,
        WorkspaceStatus::Waiting => StatusBucket::Waiting,
        WorkspaceStatus::Attention => StatusBucket::Attention,
        WorkspaceStatus::Done => StatusBucket::Done,
    }
}

fn count(value: f64) -> u64 {
    if value.is_finite() && value > 0.0 {
        value.round() as u64
    } else {
        0
    }
}

/// The descriptor data a sidebar row and the header read, beyond identity and agents.
pub(crate) struct DescriptorFacts {
    pub(crate) project_name: String,
    pub(crate) title: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) kind: WorkspaceKind,
    pub(crate) server_status: StatusBucket,
    pub(crate) diff_stat: Option<DiffStat>,
    pub(crate) pull_request: Option<PullRequestHint>,
    pub(crate) git: Option<GitSummary>,
}

/// Upstream's sidebar entry fields of a descriptor (`use-sidebar-workspaces-list.ts`): the
/// custom project name first, the trimmed current branch (a detached `HEAD` is none), the PR hint
/// (upstream reads `githubRuntime.pullRequest` whatever `featuresEnabled` says), and the git
/// facts the header's actions read.
pub(crate) fn descriptor_facts(workspace: &WorkspaceDescriptor) -> DescriptorFacts {
    let git_runtime = workspace.git_runtime.as_value();
    // Upstream `normalizeCurrentBranch(workspace.gitRuntime?.currentBranch)`: the live
    // runtime's branch (none on a detached HEAD); the stored descriptor branch only for a
    // host that sends no git runtime.
    let branch = match git_runtime {
        Some(runtime) => runtime.current_branch.as_value(),
        None => workspace.branch.as_value(),
    }
    .map(|branch| branch.trim().to_owned())
    .filter(|branch| !branch.is_empty() && branch != "HEAD");
    let pull_request = descriptor_pr(workspace).and_then(pull_request_hint);
    let kind = match workspace.workspace_kind {
        paseo_protocol::workspace::WorkspaceKind::Worktree => WorkspaceKind::Worktree,
        paseo_protocol::workspace::WorkspaceKind::LocalCheckout
        | paseo_protocol::workspace::WorkspaceKind::Checkout => WorkspaceKind::LocalCheckout,
        paseo_protocol::workspace::WorkspaceKind::Directory => WorkspaceKind::Directory,
    };
    DescriptorFacts {
        project_name: workspace
            .project_custom_name
            .as_value()
            .filter(|name| !name.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| workspace.project_display_name.or_empty().to_owned()),
        title: workspace
            .title
            .as_value()
            .filter(|title| !title.trim().is_empty())
            .cloned(),
        branch,
        kind,
        server_status: status_bucket(workspace.status),
        diff_stat: workspace.diff_stat.as_value().map(|stat| DiffStat {
            additions: count(stat.additions),
            deletions: count(stat.deletions),
        }),
        pull_request,
        git: git_runtime.map(|runtime| GitSummary {
            pr: GitPr {
                enabled: workspace
                    .github_runtime
                    .as_value()
                    .and_then(|r| r.features_enabled)
                    .unwrap_or(false),
                url: descriptor_pr(workspace)
                    .filter(|p| !p.url.is_empty())
                    .map(|p| p.url.clone()),
                ..Default::default()
            },
            is_dirty: runtime.is_dirty.as_value().copied().unwrap_or(false),
            ahead: runtime
                .ahead_of_origin
                .as_value()
                .map(|ahead| count(*ahead)),
            behind: runtime
                .behind_of_origin
                .as_value()
                .map(|behind| count(*behind)),
            ahead_of_base: runtime
                .ahead_behind
                .as_value()
                .map_or(0, |counts| count(counts.ahead)),
            has_remote: runtime
                .remote_url
                .as_value()
                .is_some_and(|url| !url.trim().is_empty()),
            remote_url: runtime.remote_url.as_value().cloned(),
            is_paseo_owned_worktree: runtime.is_paseo_owned_worktree.unwrap_or(false),
            upstream_state: None,
            sync_remotes: None,
            ..GitSummary::default()
        }),
    }
}

/// Upstream ja `agentList.status.*` for a daemon agent status.
fn agent_status_label(snapshot: &AgentSnapshot) -> &'static str {
    match snapshot.status {
        paseo_protocol::AgentStatus::Initializing => "起動中",
        paseo_protocol::AgentStatus::Idle => "アイドル",
        paseo_protocol::AgentStatus::Running => "実行中",
        paseo_protocol::AgentStatus::Error => "エラー",
        paseo_protocol::AgentStatus::Closed => "クローズ",
    }
}

/// The 履歴 rows in the requested sort order.
pub(crate) fn history_entries(
    entries: &[AgentDirectoryResponseEntry],
    lang: Lang,
) -> Vec<HistoryEntry> {
    entries
        .iter()
        .map(|entry| {
            let agent = &entry.agent;
            let project = entry.project.as_option();
            HistoryEntry {
                archive: agent.archived_at.as_value().map(|at| {
                    crate::command_center::ArchiveMetadata {
                        at: at.clone(),
                        name: project.and_then(|p| p.workspace_name.as_value().cloned()),
                        project: project.map(|p| p.project_name.clone()).unwrap_or_default(),
                        branch: project
                            .and_then(|p| p.checkout.current_branch.as_option().cloned()),
                    }
                }),
                // Without a project, the entry has no placement to name its workspace.
                has_workspace_placement: project
                    .is_none_or(|p| p.workspace_name.as_value().is_some()),
                agent_id: agent.id.clone(),
                workspace_id: agent.workspace_id.clone(),
                title: agent
                    .title
                    .as_option()
                    .filter(|title| !title.trim().is_empty())
                    .cloned()
                    .unwrap_or_else(|| tr(lang, "新しいセッション").to_owned()),
                provider: crate::bridge::provider_label(&agent.provider),
                status_label: agent_status_label(agent).to_owned(),
                archived: agent.archived_at.as_value().is_some(),
                cwd: agent.cwd.clone(),
                updated: agent.updated_at.clone(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::sidebar_model::CheckSummary;

    #[test]
    fn pr_writes_require_explicit_denial() {
        let mut payload: CheckoutPrStatusPayload = serde_json::from_value(json!({
            "cwd":"/repo", "githubFeaturesEnabled":true, "forge":"gitea",
            "status":null, "error":null, "requestId":"r"
        }))
        .unwrap();
        let caps = BTreeMap::from([("gitea".to_owned(), false)]);
        assert!(!GitPr::from_status_with_writes(&payload, None).read_only);
        assert!(GitPr::from_status_with_writes(&payload, Some(&caps)).read_only);
        payload.forge = "github".into();
        assert!(!GitPr::from_status_with_writes(&payload, Some(&caps)).read_only);
    }

    #[test]
    fn base_refs_reply_reports_one_change_per_query() {
        use crate::bridge::{BranchQuery, BridgeCommand};
        use crate::sidebar_actions::{drain_base_refs, query_base_refs};

        let mut state = crate::State::default();
        let (commands, received) = std::sync::mpsc::channel();
        state.bridge_commands = Some(commands);
        for result in [
            Ok(vec!["refs/heads/main".to_owned()]),
            Err("offline".to_owned()),
        ] {
            state.base_refs = Default::default();
            query_base_refs(&mut state);
            let BridgeCommand::Branch(BranchQuery::ExactRefs { reply, .. }) =
                received.try_recv().unwrap()
            else {
                panic!("expected exact refs query");
            };
            assert!(!drain_base_refs(&mut state));
            reply.set(result.clone()).unwrap();
            assert!(drain_base_refs(&mut state));
            assert_eq!(state.base_refs.get(), Some(&result));
            assert!(!drain_base_refs(&mut state));
        }
    }

    fn fixture(name: &str) -> String {
        let path =
            crate::test_paths::manifest_dir().join(format!("../../tests/fixtures/protocol/{name}"));
        std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    fn session_frame(frame: &str) -> SessionOutboundMessage {
        match paseo_protocol::decode_ws_outbound(frame).expect("frame decodes") {
            paseo_protocol::WSOutboundMessage::Session { message } => message,
            other => panic!("expected a session frame, got {other:?}"),
        }
    }

    fn session(message: Value) -> SessionOutboundMessage {
        session_frame(&json!({ "type": "session", "message": message }).to_string())
    }

    /// The fixture frame with its request id replaced by `request_id`.
    fn fixture_for(name: &str, request_id: &str) -> SessionOutboundMessage {
        let mut frame: Value = serde_json::from_str(&fixture(name)).unwrap();
        frame["message"]["payload"]["requestId"] = json!(request_id);
        session_frame(&frame.to_string())
    }

    fn request_id(message: &SessionInboundMessage) -> String {
        paseo_protocol::request_id(message)
            .expect("request id")
            .to_owned()
    }

    #[test]
    fn shared_checkout_finishes_both_commits_after_refetch() {
        let mut sidebar = SidebarRequests::default();
        let cwd = "/Users/dev/src/libesim";
        let mut latest = String::new();
        for workspace in ["a", "b"] {
            let request = sidebar.git_request(workspace.into(), cwd.into(), GitRequest::Commit);
            let reply = session(json!({"type":"checkout_commit_response","payload":{
                "cwd":cwd,"success":true,"error":null,"requestId":request_id(&request)
            }}));
            assert!(sidebar.observe(&reply).unwrap().events.is_empty());
            latest = sidebar.checkout_request().unwrap().1;
        }
        let reply = fixture_for("checkout_status_response_git.json", &latest);
        let status = sidebar.checkout_status(&reply).unwrap();
        let events = sidebar.finish_commit(&status.cwd);
        let ids = events
            .iter()
            .map(|event| match event {
                BridgeEvent::GitActionFinished {
                    workspace_id,
                    action: GitAction::Commit,
                    error: None,
                } => workspace_id.as_str(),
                _ => panic!("expected commit completion"),
            })
            .collect::<Vec<_>>();
        assert_eq!(ids, ["a", "b"]);
        assert!(sidebar.finish_commit(cwd).is_empty());
    }

    fn descriptor(name: &str) -> WorkspaceDescriptor {
        match session_frame(&fixture(name)) {
            SessionOutboundMessage::WorkspaceUpdate { payload } => match *payload {
                paseo_protocol::workspace::WorkspaceUpdateKind::Upsert { workspace, .. } => {
                    *workspace
                }
                other => panic!("expected an upsert, got {other:?}"),
            },
            SessionOutboundMessage::FetchWorkspacesResponse { payload } => {
                payload.entries[0].clone()
            }
            other => panic!("expected a workspace frame, got {other:?}"),
        }
    }

    #[test]
    fn checkout_pr_fills_missing_descriptor_and_inline_update_supersedes_old_reply() {
        let SessionOutboundMessage::CheckoutStatusUpdate { mut payload } =
            session_frame(&fixture("checkout_status_update.json"))
        else {
            panic!()
        };
        let mut pr = payload.pr_status.take().unwrap();
        let mut ws = descriptor("fetch_workspaces_response_runtime_no_pr.json");
        ws.workspace_directory = pr.cwd.clone();
        let mut with_pr = descriptor("workspace_update_git_runtime.json");
        with_pr.workspace_directory = pr.cwd.clone();
        let rows = BTreeMap::from([
            (ws.id.clone(), ws.clone()),
            (with_pr.id.clone(), with_pr.clone()),
        ]);
        let mut prs = SidebarPrs::default();
        prs.observe(&rows);
        pr.request_id = request_id(&prs.next_request().unwrap());
        prs.observe(&rows);
        assert!(prs.next_request().is_none());
        let status = pr.status.0.as_mut().unwrap();
        status.url = "https://gitlab.example/org/repo/-/merge_requests/7".into();
        status.is_merged = true;
        assert!(prs.reply(&pr));
        let mut facts = descriptor_facts(&ws);
        prs.project(&ws, &mut facts);
        let hint = facts.pull_request.unwrap();
        assert_eq!(hint.number, Some(7));
        assert_eq!(hint.state, PrState::Merged);
        assert_eq!(hint.checks, Some(CheckSummary::Running));
        let mut facts = descriptor_facts(&with_pr);
        prs.project(&with_pr, &mut facts);
        assert_eq!(facts.pull_request.unwrap().number, Some(366));

        assert!(prs.update(&payload));
        pr.request_id = request_id(&prs.next_request().unwrap());
        payload.status.request_id = "another".into();
        assert!(!prs.update(&payload));
        assert!(prs.next_request().is_none());
        payload.pr_status = Some(pr.clone());
        assert!(prs.update(&payload));
        pr.status.0 = None;
        assert!(!prs.reply(&pr));
        payload.pr_status = Some(pr);
        assert!(prs.update(&payload));
        prs.observe(&rows);
        assert!(prs.next_request().is_none());
        let mut facts = descriptor_facts(&ws);
        prs.project(&ws, &mut facts);
        assert!(facts.pull_request.is_none());
    }

    #[test]
    fn descriptor_facts_project_branch_diff_pull_request_and_git_state() {
        let facts = descriptor_facts(&descriptor("workspace_update_git_runtime.json"));
        assert_eq!(facts.project_name, "libesim");
        assert_eq!(facts.title, None);
        assert_eq!(facts.branch.as_deref(), Some("feature/libesim-317"));
        assert_eq!(facts.kind, WorkspaceKind::LocalCheckout);
        assert_eq!(facts.server_status, StatusBucket::Done);
        assert_eq!(
            facts.diff_stat,
            Some(DiffStat {
                additions: 11,
                deletions: 1
            })
        );
        let pull_request = facts.pull_request.expect("pull request hint");
        assert_eq!(pull_request.number, Some(366));
        assert_eq!(pull_request.state, PrState::Merged);
        assert!(!pull_request.draft);
        // A skipped check counts as settled, so success plus skipped passes.
        assert_eq!(pull_request.checks, Some(CheckSummary::Passed));
        let git = facts.git.expect("git summary");
        assert!(git.is_dirty);
        assert_eq!(git.ahead, Some(0));
        assert_eq!(git.behind, Some(0));
    }

    #[test]
    fn descriptor_facts_hide_detached_head_and_missing_pull_requests() {
        let mut workspace = descriptor("fetch_workspaces_response_runtime_no_pr.json");
        let facts = descriptor_facts(&workspace);
        assert_eq!(facts.branch.as_deref(), Some("main"));
        assert_eq!(facts.pull_request, None);
        assert_eq!(facts.diff_stat, None);

        let mut value = serde_json::to_value(&workspace).unwrap();
        value["gitRuntime"]["currentBranch"] = json!("  HEAD ");
        value["branch"] = json!(null);
        value["githubRuntime"]["featuresEnabled"] = json!(false);
        value["projectCustomName"] = json!("Acme");
        value["title"] = json!("Renamed");
        workspace = serde_json::from_value(value).unwrap();
        let facts = descriptor_facts(&workspace);
        assert_eq!(facts.branch, None);
        assert_eq!(facts.project_name, "Acme");
        assert_eq!(facts.title.as_deref(), Some("Renamed"));

        // A detached checkout shows no branch, not the stored one it last had.
        let mut value = serde_json::to_value(&workspace).unwrap();
        value["gitRuntime"]["currentBranch"] = json!(null);
        value["branch"] = json!("stale");
        let detached: WorkspaceDescriptor = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(descriptor_facts(&detached).branch, None);
        // A host without a git runtime still shows the descriptor's branch.
        value.as_object_mut().unwrap().remove("gitRuntime");
        let legacy: WorkspaceDescriptor = serde_json::from_value(value).unwrap();
        assert_eq!(descriptor_facts(&legacy).branch.as_deref(), Some("stale"));
    }

    #[test]
    fn pull_request_hints_follow_select_pr_hint_from_status() {
        let workspace = descriptor("workspace_update_git_runtime.json");
        let mut value = serde_json::to_value(&workspace).unwrap();
        value["githubRuntime"]["featuresEnabled"] = json!(false);
        let shown: WorkspaceDescriptor = serde_json::from_value(value.clone()).unwrap();
        assert!(descriptor_facts(&shown).pull_request.is_some());
        value["githubRuntime"]["pullRequest"]["url"] = json!("https://github.com/org/libesim");
        let numberless: WorkspaceDescriptor = serde_json::from_value(value).unwrap();
        assert_eq!(descriptor_facts(&numberless).pull_request, None);
    }

    #[test]
    fn pull_request_hint_maps_open_draft_and_running_checks() {
        let mut workspace = descriptor("workspace_update_git_runtime.json");
        let mut value = serde_json::to_value(&workspace).unwrap();
        let pull_request = &mut value["githubRuntime"]["pullRequest"];
        pull_request["state"] = json!("open");
        pull_request["isMerged"] = json!(false);
        pull_request["isDraft"] = json!(true);
        pull_request["checks"][0]["status"] = json!("pending");
        pull_request["url"] = json!("https://github.com/org/libesim/pull/401");
        workspace = serde_json::from_value(value).unwrap();
        let hint = descriptor_facts(&workspace).pull_request.unwrap();
        assert_eq!(hint.state, PrState::Open);
        assert!(hint.draft);
        // The number comes from the URL first, as upstream's `parsePullRequestNumber`.
        assert_eq!(hint.number, Some(401));
        assert_eq!(hint.checks, Some(CheckSummary::Running));
    }

    #[test]
    fn workspace_archives_are_independent_and_correlated_out_of_order() {
        use crate::bridge::WorkspaceActionEvent::Archived;

        let mut sidebar = SidebarRequests::default();
        let archive = |id: &str| WorkspaceAction::Archive {
            workspace_id: id.to_owned(),
            force: false,
        };
        let first = request_id(&sidebar.action_request(archive("w1")));
        let second = request_id(&sidebar.action_request(archive("w2")));
        let canceled = session(json!({
            "type":"archive_workspace_response",
            "payload":{"requestId":second,"workspaceId":"w2","archivedAt":null,
            "error":"Canceled by another client","canceled":true}
        }));
        assert!(matches!(
            sidebar.observe(&canceled).unwrap().events.as_slice(),
            [BridgeEvent::WorkspaceAction(Archived { workspace_id, error: Some(_) })]
                if workspace_id == "w2"
        ));
        assert!(sidebar.observe(&canceled).is_none());
        let response = fixture_for("archive_workspace_response.json", &first);
        assert!(matches!(
            sidebar.observe(&response).unwrap().events.as_slice(),
            [BridgeEvent::WorkspaceAction(Archived { workspace_id, error: None })]
                if workspace_id == "w1"
        ));
        let id = request_id(&sidebar.action_request(archive("w3")));
        assert!(matches!(
            sidebar.reject(&id, "Permission denied".to_owned()),
            Some(BridgeEvent::WorkspaceAction(Archived { workspace_id, error: Some(message) }))
                if workspace_id == "w3" && message == "Permission denied"
        ));
    }

    #[test]
    fn pin_requests_report_the_answer_or_the_rejection() {
        let mut sidebar = SidebarRequests::default();
        let request = sidebar.pin_request("ws_libesim_317".to_owned(), true);
        let id = request_id(&request);
        assert!(matches!(
            request,
            SessionInboundMessage::WorkspacePinSet { pinned: true, .. }
        ));

        // A reply to someone else's request is not the sidebar's.
        assert!(
            sidebar
                .observe(&fixture_for("workspace_pin_set_response.json", "other"))
                .is_none()
        );
        let observed = sidebar
            .observe(&fixture_for("workspace_pin_set_response.json", &id))
            .expect("pin reply");
        assert!(matches!(
            observed.events.as_slice(),
            [BridgeEvent::WorkspacePinFinished { workspace_id, error: None }]
                if workspace_id == "ws_libesim_317"
        ));
        // Answered once.
        assert!(
            sidebar
                .observe(&fixture_for("workspace_pin_set_response.json", &id))
                .is_none()
        );

        let request = sidebar.pin_request("ws_x".to_owned(), false);
        let id = request_id(&request);
        assert!(sidebar.reject("unknown", "nope".to_owned()).is_none());
        assert!(matches!(
            sidebar.reject(&id, "Workspace not found".to_owned()),
            Some(BridgeEvent::WorkspacePinFinished { workspace_id, error: Some(message) })
                if workspace_id == "ws_x" && message == "Workspace not found"
        ));
    }

    #[test]
    fn workspace_create_reply_carries_the_descriptor_for_the_directory() {
        let mut sidebar = SidebarRequests::default();
        let request = sidebar.create_workspace_request(
            Some("proj_libesim".to_owned()),
            "/Users/dev/src/libesim".to_owned(),
        );
        let id = request_id(&request);
        match &request {
            SessionInboundMessage::WorkspaceCreate(payload) => match &payload.source {
                WorkspaceCreateSource::Directory { path, project_id } => {
                    assert_eq!(path, "/Users/dev/src/libesim");
                    assert_eq!(project_id.as_deref(), Some("proj_libesim"));
                }
                other => panic!("expected a directory source, got {other:?}"),
            },
            other => panic!("expected workspace.create.request, got {other:?}"),
        }
        let workspace =
            serde_json::to_value(descriptor("workspace_update_git_runtime.json")).unwrap();
        let observed = sidebar
            .observe(&session(json!({
                "type": "workspace.create.response",
                "payload": { "requestId": id, "workspace": workspace, "setupTerminalId": null, "error": null }
            })))
            .expect("create reply");
        assert_eq!(
            observed.created_workspace.map(|workspace| workspace.id),
            Some("ws_libesim_317".to_owned())
        );
        assert!(matches!(
            observed.events.as_slice(),
            [BridgeEvent::WorkspaceCreated { workspace_id }] if workspace_id == "ws_libesim_317"
        ));

        let request = sidebar.create_workspace_request(None, "/tmp/x".to_owned());
        let id = request_id(&request);
        let observed = sidebar
            .observe(&session(json!({
                "type": "workspace.create.response",
                "payload": { "requestId": id, "workspace": null, "setupTerminalId": null, "error": "Path is not a directory" }
            })))
            .expect("create failure");
        assert!(observed.created_workspace.is_none());
        assert!(matches!(
            observed.events.as_slice(),
            [BridgeEvent::WorkspaceCreateFailed { message }] if message == "Path is not a directory"
        ));
    }

    #[test]
    fn history_refresh_matches_status_and_rpc_errors() {
        let mut sidebar = SidebarRequests::default();
        let request = sidebar.refresh_request("r".into(), "a".into());
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({"type":"refresh_agent_request","agentId":"a","requestId":"r"})
        );
        let reply = session(
            json!({"type":"status","payload":{"status":"agent_refreshed","agentId":"a","requestId":"r"}}),
        );
        assert!(
            matches!(sidebar.observe(&reply).unwrap().events.as_slice(),[BridgeEvent::HistoryRefreshed{request_id}] if request_id=="r")
        );
        assert!(sidebar.observe(&reply).is_none());
        sidebar.refresh_request("f".into(), "a".into());
        assert!(
            matches!(sidebar.reject("f","failed".into()),Some(BridgeEvent::HistoryFailed{request_id,..}) if request_id=="f")
        );
    }

    #[test]
    fn legacy_history_pages_without_search() {
        let mut sidebar = SidebarRequests::default();
        let request = sidebar.history_request(
            HistoryQuery::new("ignored", Some("next".into()), None),
            false,
        );
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire["type"], "fetch_agents_request");
        assert_eq!(wire["filter"], json!({"includeArchived":true}));
        assert!(wire.get("search").is_none());
        assert_eq!(
            wire["sort"],
            json!([{"key":"updated_at","direction":"desc"}])
        );
        assert_eq!(wire["page"], json!({"limit":200,"cursor":"next"}));
        let response = session(json!({"type":"fetch_agents_response","payload":{
            "requestId":request_id(&request),"entries":[],
            "pageInfo":{"nextCursor":"more","prevCursor":null,"hasMore":true}
        }}));
        assert!(
            matches!(sidebar.observe(&response).unwrap().events.as_slice(), [BridgeEvent::History {next:Some(cursor),..}] if cursor=="more")
        );
    }

    #[test]
    fn only_workspace_history_excludes_subagents() {
        let mut palette = HistoryQuery::new("needle", None, None);
        palette.archived_only = true;
        let wire = serde_json::to_value(history_payload(palette)).unwrap();
        assert_eq!(wire["search"], "needle");
        assert_eq!(wire["filter"], json!({"archivedOnly":true}));
        assert_eq!(wire["page"], json!({"limit":200}));
        assert_eq!(
            wire["sort"],
            json!([{"key":"archived_at","direction":"desc"}])
        );
        let archived = serde_json::to_value(history_payload(HistoryQuery::new(
            " ",
            None,
            Some("ws".into()),
        )))
        .unwrap();
        assert_eq!(
            archived["filter"],
            json!({"workspaceId":"ws","archivedOnly":true,"excludeSubagents":true})
        );
        assert_eq!(archived["page"], json!({"limit":5}));
        assert_eq!(
            archived["sort"],
            json!([{"key":"archived_at","direction":"desc"}])
        );
        assert!(archived.get("search").is_none());
    }

    #[test]
    fn history_reads_archived_agents_newest_first_with_upstream_labels() {
        let mut sidebar = SidebarRequests::default();
        let request =
            sidebar.history_request(HistoryQuery::new("  foo ", Some("next".into()), None), true);
        let id = request_id(&request);
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire["type"], "fetch_agent_history_request");
        assert!(wire.get("filter").is_none());
        assert_eq!(wire["search"], "foo");
        assert_eq!(wire["page"], json!({"limit":200,"cursor":"next"}));
        assert_eq!(
            wire["sort"],
            json!([{"key":"updated_at","direction":"desc"}])
        );
        let agent = |id: &str, updated: &str, status: &str, archived: Option<&str>| {
            let mut agent: Value = serde_json::from_str(&fixture("agent_snapshot.json")).unwrap();
            agent["id"] = json!(id);
            agent["updatedAt"] = json!(updated);
            agent["status"] = json!(status);
            if let Some(archived) = archived {
                agent["archivedAt"] = json!(archived);
                agent["title"] = json!("Old work");
            }
            json!({
                "agent": agent,
                "project": {
                    "projectKey": "project",
                    "workspaceName": archived.map(|_| "Workspace"),
                    "projectName": "Project",
                    "checkout": {
                        "cwd": "/repo", "isGit": false, "currentBranch": null, "remoteUrl": null,
                        "worktreeRoot": null, "isPaseoOwnedWorktree": false, "mainRepoRoot": null
                    }
                }
            })
        };
        let observed = sidebar
            .observe(&session(json!({
                "type": "fetch_agent_history_response",
                "payload": {
                    "requestId": id,
                    "entries": [
                        agent("agt_new", "2026-12-12T05:07:57.000Z", "running", None),
                        agent("agt_old", "2026-12-01T00:00:00.000Z", "closed", Some("2026-12-02T00:00:00.000Z")),
                    ],
                    "pageInfo": { "nextCursor": "more", "prevCursor": null, "hasMore": true }
                }
            })))
            .expect("history reply");
        let [BridgeEvent::History { entries, next, .. }] = observed.events.as_slice() else {
            panic!("expected history, got {:?}", observed.events);
        };
        assert_eq!(next.as_deref(), Some("more"));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].agent_id, "agt_new");
        assert_eq!(entries[0].status_label, "実行中");
        assert_eq!(entries[0].title, "新しいセッション");
        assert_eq!(entries[0].updated, "2026-12-12T05:07:57.000Z");
        assert!(!entries[0].archived);
        assert!(!entries[0].has_workspace_placement);
        assert!(entries[1].has_workspace_placement);
        assert_eq!(entries[1].agent_id, "agt_old");
        assert_eq!(entries[1].status_label, "クローズ");
        assert_eq!(entries[1].title, "Old work");
        assert!(entries[1].archived);

        // The directory's own fetch_agents replies are not the history's.
        assert!(
            sidebar
                .observe(&session(json!({
                    "type": "fetch_agents_response",
                    "payload": { "requestId": "directory", "entries": [],
                        "pageInfo": { "nextCursor": null, "prevCursor": null, "hasMore": false } }
                })))
                .is_none()
        );
    }

    #[test]
    fn legacy_usage_available_preserves_meter_data() {
        let provider: ProviderUsage = serde_json::from_value(json!({
            "providerId":"claude","displayName":"Claude","sourceLabel":"ignored",
            "status":"available","planLabel":"Max","fetchedAt":"2026-12-15T01:00:00Z",
            "windows":[{"id":"a","label":"A","remainingPct":75}],
            "balances":[{"id":"b","label":"Budget","remaining":7.66,"limit":20,"unit":"usd"}],
            "details":[{"id":"d","label":"Plan","value":"Max"}]
        }))
        .unwrap();
        let entry = legacy_usage_report(&provider, "2026-12-15T02:00:00Z");
        assert_eq!(entry.id, "claude");
        assert_eq!(entry.source_id, entry.id);
        assert_eq!(entry.source_label, "Claude");
        assert_eq!(entry.account.label, None);
        assert_eq!(entry.fetched_at, "2026-12-15T01:00:00Z");
        let UsageEntryReport::Available(report) = entry.report else {
            panic!("expected available")
        };
        assert_eq!(report.plan_label.as_deref(), Some("Max"));
        assert_eq!(report.windows, provider.windows);
        assert_eq!(report.balances, provider.balances);
        assert_eq!(report.details, provider.details);
    }

    #[test]
    fn legacy_usage_failures_keep_text_and_list_timestamp() {
        let mut provider: ProviderUsage = serde_json::from_value(json!({
            "providerId":"codex","displayName":"Codex","status":"error","planLabel":null,
            "windows":[],"error":"offline","fetchedAt":null
        }))
        .unwrap();
        let timestamp = "2026-12-15T02:00:00Z";
        let entry = legacy_usage_report(&provider, timestamp);
        assert_eq!(entry.fetched_at, timestamp);
        assert!(matches!(entry.report, UsageEntryReport::Error(e) if e.error == "offline"));
        provider.status = ProviderUsageStatus::Unavailable;
        assert!(matches!(legacy_usage_report(&provider, timestamp).report,
            UsageEntryReport::Unavailable { problem: UsageProblem::NoQuota { detail } } if detail == "offline"));
    }

    #[test]
    fn legacy_usage_refresh_settles_and_removes_missing_providers() {
        let mut sidebar = SidebarRequests {
            legacy_usage: true,
            ..Default::default()
        };
        let mut providers = vec![json!({
            "providerId":"claude","displayName":"Claude","status":"available",
            "planLabel":null,"windows":[{"id":"a","label":"A","remainingPct":75}]
        })];
        for force in [false, true] {
            let SessionInboundMessage::ProviderUsageList { request_id } =
                sidebar.usage_request(force)
            else {
                panic!("expected legacy list");
            };
            assert!(sidebar.usage_pending());
            let response = SessionOutboundMessage::ProviderUsageListResponse {
                payload: serde_json::from_value(json!({
                    "requestId":request_id,"fetchedAt":"2026-12-15T02:00:00Z","providers":providers
                }))
                .unwrap(),
            };
            let observed = sidebar.observe(&response).unwrap();
            let [BridgeEvent::UsageReports { reports }] = observed.events.as_slice() else {
                panic!("expected usage reports");
            };
            assert_eq!(reports.len(), providers.len());
            if !force {
                assert_eq!(reports[0].glyph, UsageGlyph::Provider("claude".into()));
                assert_eq!(reports[0].windows.len(), 1);
            }
            assert!(!sidebar.usage_pending());
            assert!(sidebar.observe(&response).is_none());
            providers.clear();
        }
    }

    #[test]
    fn agent_usage_streams_apart_from_the_hosts_list() {
        let mut sidebar = SidebarRequests::default();
        let agent = AgentRef {
            server_id: None,
            agent_id: "agt_1".into(),
        };
        let ask = |sidebar: &mut SidebarRequests, id, force| {
            let request = sidebar.agent_usage_request(agent.clone(), id, force);
            let wire = serde_json::to_value(request).unwrap();
            assert_eq!(wire["type"], "usage.list_reports.request");
            assert_eq!(wire["agentId"], "agt_1");
            assert_eq!(
                wire["forceRefresh"],
                if force { json!(true) } else { Value::Null }
            );
            wire["requestId"].as_str().unwrap().to_owned()
        };
        let message = |value| serde_json::from_value::<SessionOutboundMessage>(value).unwrap();
        let report = json!({
            "id":"acme:work","sourceId":"acme","sourceLabel":"Acme","account":{},
            "fetchedAt":"2026-12-22T00:00:00Z","report":{"status":"available","windows":[]}
        });
        let entry: UsageReportEntry = serde_json::from_value(report.clone()).unwrap();
        let pushed = SessionOutboundMessage::OtherStatus {
            payload: Box::new(
                paseo_protocol::OtherStatusPayload::usage_report_changed(&entry).unwrap(),
            ),
        };
        let is_push = |event: &BridgeEvent| matches!(event, BridgeEvent::AgentUsagePushed { .. });
        // Nobody asked for this report on an agent's behalf yet.
        let observed = sidebar.observe(&pushed);
        assert!(!observed.is_some_and(|o| o.events.iter().any(is_push)));

        let id = ask(&mut sidebar, 7, false);
        let update = message(json!({"type":"usage.list_reports.update","payload":{
            "requestId":id,"report":report
        }}));
        let events = sidebar.observe(&update).unwrap().events;
        assert!(matches!(events.as_slice(), [
            BridgeEvent::AgentUsageReport { request_id: 7, report, .. }
        ] if report.id == "acme:work"));
        let done = message(json!({"type":"usage.list_reports.response","payload":{
            "requestId":id,"error":null
        }}));
        let events = sidebar.observe(&done).unwrap().events;
        assert!(matches!(
            events.as_slice(),
            [BridgeEvent::AgentUsageFinished {
                request_id: 7,
                error: None,
                ..
            }]
        ));
        assert!(sidebar.observe(&update).is_none());
        assert!(sidebar.observe(&pushed).unwrap().events.iter().any(is_push));

        let id = ask(&mut sidebar, 8, true);
        assert!(matches!(
            sidebar.reject(&id, "refused".into()),
            Some(BridgeEvent::AgentUsageFinished { request_id: 8, error: Some(error), .. })
                if error == "refused"
        ));
    }

    #[test]
    fn usage_balance_detail_and_remaining() {
        let frame: Value =
            serde_json::from_str(&fixture("usage_list_reports_update.json")).unwrap();
        let mut entry: UsageReportEntry =
            serde_json::from_value(frame["message"]["payload"]["report"].clone()).unwrap();
        let available = json!({
            "windows":[{"id":"a","label":"A","remainingPct":75}],
            "balances":[{"id":"b","label":"Budget","remaining":7.66,"limit":20,"unit":"usd","tone":"warning"}],
            "details":[{"id":"d","label":"Plan","value":"Max","tone":"danger"}]
        });
        entry.report = UsageEntryReport::Available(serde_json::from_value(available).unwrap());
        let report = usage_report_view(&entry, Lang::Ja);
        let w = &report.windows[0];
        assert_eq!(w.source_id, entry.source_id);
        assert_eq!(w.used_pct, Some(25.));
        assert_eq!(
            w.display_percent(crate::preferences::UsageDisplay::Remaining),
            Some(75.)
        );
        let b = &report.balances[0];
        assert_eq!(
            b.amount(false, crate::i18n::Lang::Ja).as_deref(),
            Some("$12.34 / $20.00")
        );
        assert!((b.used_pct().unwrap() - 61.7).abs() < 1e-6);
        assert_eq!(b.tone, Some(UsageTone::Warning));
        assert_eq!(report.details[0].value, "Max");
        assert_eq!(report.details[0].tone, Some(UsageTone::Danger));
    }

    #[test]
    fn usage_updates_accumulate_and_pushes_replace_reports() {
        let mut sidebar = SidebarRequests::default();
        let request = sidebar.usage_request(true);
        let id = request_id(&request);
        assert!(sidebar.usage_pending());
        assert!(matches!(
            &request,
            SessionInboundMessage::UsageListReports(payload) if payload.force_refresh == Some(true)
        ));

        let observed = sidebar
            .observe(&fixture_for("usage_list_reports_update.json", &id))
            .expect("usage update");
        let [BridgeEvent::UsageReports { reports }] = observed.events.as_slice() else {
            panic!("expected usage reports");
        };
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].glyph, UsageGlyph::Provider("claude".into()));
        assert_eq!(reports[0].plan_label.as_deref(), Some("Max"));
        assert_eq!(reports[0].account_label.as_deref(), Some("me@example.com"));
        assert_eq!(reports[0].windows[1].short_label.as_deref(), Some("wk"));
        assert_eq!(reports[0].windows[1].used_pct, Some(12.25));
        assert_eq!(reports[0].windows[1].tone, Some(UsageTone::Default));

        let observed = sidebar
            .observe(&fixture_for(
                "usage_list_reports_update_unavailable.json",
                &id,
            ))
            .expect("second report");
        let [BridgeEvent::UsageReports { reports }] = observed.events.as_slice() else {
            panic!("expected usage reports");
        };
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[1].glyph, UsageGlyph::Provider("codex".into()));
        assert_eq!(
            reports[1].problem.as_deref(),
            Some("ログインの有効期限が切れています")
        );
        assert!(reports[1].windows.is_empty());

        let observed = sidebar
            .observe(&fixture_for("usage_list_reports_response.json", &id))
            .expect("usage response");
        assert!(matches!(
            observed.events.as_slice(),
            [BridgeEvent::UsageReports { reports }] if reports.len() == 2
        ));
        assert!(!sidebar.usage_pending());

        // A push replaces the report with the same id without adding one.
        let observed = sidebar
            .observe(&session_frame(&fixture("status_usage_report_changed.json")))
            .expect("usage push");
        assert!(matches!(
            observed.events.as_slice(),
            [BridgeEvent::UsageReports { reports }] if reports.len() == 2
        ));

        let request = sidebar.usage_request(false);
        let id = request_id(&request);
        assert!(matches!(
            sidebar.reject(&id, "Usage is off on this host.".to_owned()),
            Some(BridgeEvent::UsageFailed { message }) if message == "Usage is off on this host."
        ));

        // A finished list drops the reports it no longer names (a logout lists none).
        let request = sidebar.usage_request(false);
        let id = request_id(&request);
        sidebar
            .observe(&fixture_for("usage_list_reports_update.json", &id))
            .expect("usage update");
        let observed = sidebar
            .observe(&fixture_for("usage_list_reports_response.json", &id))
            .expect("usage response");
        assert!(matches!(
            observed.events.as_slice(),
            [BridgeEvent::UsageReports { reports }] if reports.len() == 1
        ));
        let request = sidebar.usage_request(false);
        let observed = sidebar
            .observe(&fixture_for(
                "usage_list_reports_response.json",
                &request_id(&request),
            ))
            .expect("empty usage response");
        assert!(matches!(
            observed.events.as_slice(),
            [BridgeEvent::UsageReports { reports }] if reports.is_empty()
        ));

        // A push for a report the last list no longer had (a logout) does not bring it back.
        let observed = sidebar
            .observe(&session_frame(&fixture("status_usage_report_changed.json")))
            .expect("usage push");
        assert!(observed.events.is_empty());
    }

    /// A usage frame with the report's `fetchedAt`, and `defaultEnabled` when given.
    fn usage_frame(
        name: &str,
        request_id: Option<&str>,
        fetched_at: &str,
        default_enabled: Option<bool>,
    ) -> SessionOutboundMessage {
        let mut frame: Value = serde_json::from_str(&fixture(name)).unwrap();
        let payload = &mut frame["message"]["payload"];
        if let Some(request_id) = request_id {
            payload["requestId"] = json!(request_id);
        }
        payload["report"]["fetchedAt"] = json!(fetched_at);
        if let Some(enabled) = default_enabled {
            payload["report"]["defaultEnabled"] = json!(enabled);
        }
        session_frame(&frame.to_string())
    }

    fn shown_usage(sidebar: &SidebarRequests) -> Vec<(String, String, Option<bool>)> {
        sidebar
            .usage
            .iter()
            .map(|report| {
                (
                    report.id.clone(),
                    report.fetched_at.clone(),
                    report.default_enabled,
                )
            })
            .collect()
    }

    #[test]
    fn usage_host_visibility_is_overridden_by_card_preference() {
        let mut sidebar = SidebarRequests::default();
        let id = request_id(&sidebar.usage_request(false));
        sidebar
            .observe(&usage_frame(
                "usage_list_reports_update.json",
                Some(&id),
                "2026-12-12T04:00:00.000Z",
                Some(false),
            ))
            .expect("streamed");
        let report = usage_report_view(&sidebar.usage[0], Lang::Ja);
        let mut prefs = crate::preferences::UsagePrefs::default();
        assert!(!report.is_visible(&prefs));
        prefs.card_visibility.insert(report.id.clone(), true);
        assert!(report.is_visible(&prefs));
    }

    #[test]
    fn usage_copies_fetched_later_win_like_upstream() {
        let mut sidebar = SidebarRequests::default();
        let id = request_id(&sidebar.usage_request(false));
        sidebar
            .observe(&usage_frame(
                "usage_list_reports_update.json",
                Some(&id),
                "2026-12-12T04:00:00.000Z",
                Some(false),
            ))
            .expect("streamed");
        // A push fetched later replaces the copy and keeps its `defaultEnabled` hint.
        sidebar
            .observe(&usage_frame(
                "status_usage_report_changed.json",
                None,
                "2026-12-12T04:05:00.000Z",
                None,
            ))
            .expect("push");
        let report_id = "claude:me@example.com".to_owned();
        assert_eq!(
            shown_usage(&sidebar),
            vec![(
                report_id.clone(),
                "2026-12-12T04:05:00.000Z".to_owned(),
                Some(false)
            )]
        );
        // An older copy still streaming for a second list does not overwrite it.
        let second = request_id(&sidebar.usage_request(false));
        sidebar
            .observe(&usage_frame(
                "usage_list_reports_update.json",
                Some(&second),
                "2026-12-12T04:01:00.000Z",
                Some(false),
            ))
            .expect("stale streamed copy");
        // Neither does an older push.
        let observed = sidebar
            .observe(&usage_frame(
                "status_usage_report_changed.json",
                None,
                "2026-12-12T04:02:00.000Z",
                None,
            ))
            .expect("stale push");
        assert!(observed.events.is_empty());
        sidebar
            .observe(&fixture_for("usage_list_reports_response.json", &second))
            .expect("response");
        assert_eq!(
            shown_usage(&sidebar),
            vec![(
                report_id,
                "2026-12-12T04:05:00.000Z".to_owned(),
                Some(false)
            )]
        );
    }

    #[test]
    fn workspace_base_picker_preserves_exact_ref_and_refreshes() {
        let mut sidebar = SidebarRequests::default();
        let base = "refs/remotes/fork/main";
        let SessionInboundMessage::WorkspaceBaseBranchSet(request) = sidebar.git_request(
            "ws".into(),
            "/repo".into(),
            GitRequest::SetBase(base.into()),
        ) else {
            panic!("expected base branch update")
        };
        assert_eq!(request.workspace_id, "ws");
        assert_eq!(request.base_ref, base);
        let reply = SessionOutboundMessage::WorkspaceBaseBranchSetResponse {
            payload: serde_json::from_value(json!({
                "requestId": request.request_id, "workspaceId": "ws",
                "accepted": true, "baseRef": base, "error": null
            }))
            .unwrap(),
        };
        let observed = sidebar.observe(&reply).unwrap();
        assert!(matches!(observed.events.as_slice(),
            [BridgeEvent::GitActionFinished { workspace_id, error: None, .. }] if workspace_id == "ws"));
        assert_eq!(sidebar.checkout_request().unwrap().0, "/repo");
    }

    #[test]
    fn git_mutations_use_exact_base_and_reread_checkout_even_on_conflict() {
        let mut sidebar = SidebarRequests::default();
        let base = "refs/remotes/origin/main";
        for (request, fixture, failure) in [
            (
                GitRequest::MergeLocally(base.into()),
                "checkout_merge_response.json",
                Some("Conflict"),
            ),
            (
                GitRequest::UpdateFromBase(base.into()),
                "checkout_merge_from_base_response.json",
                None,
            ),
            (GitRequest::Refresh, "checkout_refresh_response.json", None),
        ] {
            let expected = request.action();
            let message = sidebar.git_request("ws".into(), "/repo".into(), request);
            match &message {
                SessionInboundMessage::CheckoutMerge(payload) => {
                    assert_eq!(payload.base_ref.as_deref(), Some(base));
                    assert_eq!(payload.strategy, Some(CheckoutMergeStrategy::Merge));
                    assert_eq!(payload.require_clean_target, Some(true));
                }
                SessionInboundMessage::CheckoutMergeFromBase(payload) => {
                    assert_eq!(payload.base_ref.as_deref(), Some(base));
                    assert_eq!(payload.require_clean_target, Some(true));
                }
                SessionInboundMessage::CheckoutRefresh { cwd, .. } => assert_eq!(cwd, "/repo"),
                other => panic!("unexpected request: {other:?}"),
            }
            let reply = fixture_for(fixture, &request_id(&message));
            let observed = sidebar.observe(&reply).unwrap();
            assert!(matches!(observed.events.as_slice(),
                [BridgeEvent::GitActionFinished { workspace_id, action, error }]
                if workspace_id == "ws" && *action == expected && error.as_deref() == failure));
            assert!(sidebar.observe(&reply).is_none());
            let (cwd, id) = sidebar.checkout_request().unwrap();
            assert_eq!(cwd, "/repo");
            sidebar.checkout_rejected(&id);
        }
    }

    #[test]
    fn git_base_relation_respects_exact_ref_and_legacy_branch_names() {
        let SessionOutboundMessage::CheckoutStatusResponse { mut payload } =
            fixture_for("checkout_status_response_git.json", "id")
        else {
            unreachable!()
        };
        let facts = CheckoutFacts::from_status(&payload).unwrap();
        assert_eq!(facts.base_ref.as_deref(), Some("refs/remotes/origin/main"));
        assert!(facts.can_merge_locally && !facts.on_base);
        if let OptionalNullable::Value(target) = &mut payload.base_ref_branch {
            target.remote = paseo_protocol::RequiredNullable::value("fork".to_owned());
        }
        assert!(
            !CheckoutFacts::from_status(&payload)
                .unwrap()
                .can_merge_locally
        );
        payload.base_ref_branch = OptionalNullable::Missing;
        payload.base_ref_exact = OptionalNullable::Missing;
        let facts = CheckoutFacts::from_status(&payload).unwrap();
        assert_eq!(facts.base_ref.as_deref(), Some("main"));
        assert!(facts.can_merge_locally);
        assert_eq!(
            base_relation(&payload, "refs/heads/feature/libesim-317"),
            (true, false)
        );
        assert_eq!(
            base_relation(&payload, "refs/remotes/fork/main"),
            (false, false)
        );
    }

    #[test]
    fn git_pr_requests_and_completions() {
        let mut sidebar = SidebarRequests::default();
        for request in [GitRequest::CreatePr, GitRequest::MergePr(PrMethod::Rebase)] {
            for success in [true, false] {
                let message = sidebar.git_request("ws".into(), "/repo".into(), request.clone());
                let id = request_id(&message);
                let (expected, mut reply) = if request == GitRequest::CreatePr {
                    (
                        json!({"type":"checkout_pr_create_request","cwd":"/repo","requestId":id}),
                        json!({"type":"checkout_pr_create_response","payload":{"cwd":"/repo","requestId":id,"number":null,"url":null,"error":null}}),
                    )
                } else {
                    (
                        json!({"type":"checkout_pr_merge_request","cwd":"/repo","requestId":id,"mergeMethod":"rebase"}),
                        json!({"type":"checkout_pr_merge_response","payload":{"cwd":"/repo","requestId":id,"success":success,"error":null}}),
                    )
                };
                assert_eq!(serde_json::to_value(message).unwrap(), expected);
                if !success {
                    reply["payload"]["error"] = json!({"code":"UNKNOWN","message":"failed"});
                }
                let observed = sidebar
                    .observe(&serde_json::from_value(reply).unwrap())
                    .unwrap();
                assert!(matches!(observed.events.as_slice(),
                    [BridgeEvent::GitActionFinished { workspace_id, action, error }]
                        if workspace_id == "ws" && *action == request.action()
                            && error.as_deref() == (!success).then_some("failed")));
                assert_eq!(sidebar.refresh_checkout.take().as_deref(), Some("/repo"));
            }
        }
    }

    #[test]
    fn git_actions_send_upstream_requests_and_report_failures() {
        let mut sidebar = SidebarRequests::default();
        let commit = sidebar.git_request(
            "ws".to_owned(),
            "/Users/dev/src/libesim".to_owned(),
            GitRequest::Commit,
        );
        assert!(matches!(
            &commit,
            SessionInboundMessage::CheckoutCommit(payload) if payload.add_all == Some(true)
                && payload.message.is_none() && payload.paths.is_none()
        ));
        let id = request_id(&commit);
        let observed = sidebar
            .observe(&fixture_for("checkout_commit_response_error.json", &id))
            .expect("commit reply");
        assert!(matches!(
            observed.events.as_slice(),
            [BridgeEvent::GitActionFinished { workspace_id, action: GitAction::Commit, error: Some(message) }]
                if workspace_id == "ws" && message == "nothing to commit, working tree clean"
        ));

        let push = sidebar.git_request("ws".to_owned(), "/repo".to_owned(), GitRequest::Push);
        assert!(matches!(push, SessionInboundMessage::CheckoutPush { .. }));
        let id = request_id(&push);
        let observed = sidebar
            .observe(&fixture_for("checkout_push_response.json", &id))
            .expect("push reply");
        assert!(matches!(
            observed.events.as_slice(),
            [BridgeEvent::GitActionFinished {
                action: GitAction::Push,
                error: None,
                ..
            }]
        ));

        let pull = sidebar.git_request("ws".to_owned(), "/repo".to_owned(), GitRequest::Pull);
        assert!(matches!(pull, SessionInboundMessage::CheckoutPull { .. }));
    }

    #[test]
    fn pull_and_push_pushes_only_after_the_pull_succeeded() {
        let mut sidebar = SidebarRequests::default();
        let pull =
            sidebar.git_request("ws".to_owned(), "/repo".to_owned(), GitRequest::PullAndPush);
        assert!(matches!(pull, SessionInboundMessage::CheckoutPull { .. }));
        let observed = sidebar
            .observe(&fixture_for(
                "checkout_pull_response.json",
                &request_id(&pull),
            ))
            .expect("pull reply");
        assert!(observed.events.is_empty(), "{:?}", observed.events);
        assert!(sidebar.checkout_request().is_none());
        let push = observed.follow_up.expect("push follows the pull");
        assert!(matches!(push, SessionInboundMessage::CheckoutPush { .. }));
        let observed = sidebar
            .observe(&fixture_for(
                "checkout_push_response.json",
                &request_id(&push),
            ))
            .expect("push reply");
        assert!(observed.follow_up.is_none());
        assert!(matches!(
            sidebar.checkout_request(),
            Some((cwd, _)) if cwd == "/repo"
        ));
        assert!(matches!(
            observed.events.as_slice(),
            [BridgeEvent::GitActionFinished {
                action: GitAction::PullAndPush,
                error: None,
                ..
            }]
        ));

        // A failed pull finishes the action without pushing.
        let pull =
            sidebar.git_request("ws".to_owned(), "/repo".to_owned(), GitRequest::PullAndPush);
        let id = request_id(&pull);
        assert!(matches!(
            sidebar.reject(&id, "pull failed".to_owned()),
            Some(BridgeEvent::GitActionFinished {
                action: GitAction::PullAndPush,
                error: Some(_),
                ..
            })
        ));
    }

    #[test]
    fn project_infos_prefer_custom_names() {
        let projects: Vec<WorkspaceProjectDescriptor> = serde_json::from_value(json!([
            {"projectId": "p1", "projectDisplayName": "saidebar", "projectRootPath": "/src/saidebar", "projectKind": "git"},
            {"projectId": "p2", "projectDisplayName": "darwind", "projectCustomName": "Darwin D", "projectRootPath": "/src/darwind", "projectKind": "git"}
        ]))
        .unwrap();
        let infos = project_infos("srv_1", &projects, []);
        assert_eq!(infos[0].name, "saidebar");
        assert_eq!(infos[1].name, "Darwin D");
        assert_eq!(infos[1].root_path, "/src/darwind");
    }

    #[test]
    fn project_infos_carry_upstream_view_keys() {
        let projects: Vec<WorkspaceProjectDescriptor> = serde_json::from_value(json!([
            {"projectId": "p1", "projectKey": "remote:github.com/acme/app", "projectDisplayName": "app", "projectRootPath": "/src/app", "projectKind": "git"},
            {"projectId": "p2", "projectDisplayName": "notes", "projectRootPath": "/src/notes", "projectKind": "directory"}
        ]))
        .unwrap();
        let mut workspace: WorkspaceDescriptor =
            serde_json::from_str(&fixture("workspace_descriptor.json")).unwrap();
        workspace.project_id = "p3".into();
        let infos = project_infos("srv_1", &projects, [&workspace]);
        let keys: Vec<_> = infos.iter().map(|info| info.view_key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "remote:github.com/acme/app",
                r#"["srv_1","p2"]"#,
                r#"["srv_1","p3"]"#
            ]
        );
    }

    mod branch_switcher {
        use super::*;
        use crate::bridge::BridgeCommand;
        use crate::sidebar_actions::{
            confirm_branch, finish_git_action, open_branches, switch_branch,
        };

        struct Harness {
            state: crate::State,
            sidebar: SidebarRequests,
            commands: std::sync::mpsc::Receiver<BridgeCommand>,
        }

        impl Harness {
            fn new() -> Self {
                let (tx, commands) = std::sync::mpsc::channel();
                let mut state = crate::State::default();
                state.live_mode = true;
                state.bridge_commands = Some(tx);
                Self {
                    state,
                    sidebar: SidebarRequests::default(),
                    commands,
                }
            }

            fn request(&mut self) -> SessionInboundMessage {
                let BridgeCommand::GitAction {
                    workspace_id,
                    cwd,
                    request,
                } = self.commands.try_recv().unwrap()
                else {
                    panic!("expected git command")
                };
                assert_eq!(cwd, self.state.selected_workspace().unwrap().path);
                self.sidebar.git_request(workspace_id, cwd, request)
            }

            fn reply(&mut self, message: SessionOutboundMessage) -> Option<SessionInboundMessage> {
                let observed = self.sidebar.observe(&message).unwrap();
                for event in observed.events {
                    let BridgeEvent::GitActionFinished {
                        workspace_id,
                        action,
                        error,
                    } = event
                    else {
                        panic!("expected completion")
                    };
                    finish_git_action(&mut self.state, &workspace_id, action, error);
                }
                observed.follow_up
            }

            fn refresh(&mut self) {
                let (cwd, id) = self.sidebar.checkout_request().unwrap();
                assert_eq!(cwd, self.state.selected_workspace().unwrap().path);
                self.sidebar.checkout_rejected(&id);
            }

            fn clean_switch(&mut self, entries: Value) {
                switch_branch(&mut self.state, "topic");
                let SessionInboundMessage::CheckoutSwitchBranch(request) = self.request() else {
                    panic!()
                };
                assert_eq!(request.branch, "topic");
                let follow = self.reply(fixture_for(
                    "checkout_switch_branch_response.json",
                    &request.request_id,
                ));
                self.refresh();
                let Some(SessionInboundMessage::StashList(list)) = follow else {
                    panic!()
                };
                assert_eq!(list.paseo_only, Some(true));
                assert_eq!(list.cwd, request.cwd);
                self.reply(session(json!({"type":"stash_list_response","payload":{
                    "requestId":list.request_id,"cwd":list.cwd,"entries":entries,"error":null
                }})));
            }
        }

        #[test]
        fn disconnect_releases_pending_switch_and_restore_prompt() {
            for prompt in [false, true] {
                let mut h = Harness::new();
                if prompt {
                    h.clean_switch(json!([{
                        "index":4,"message":"paseo-auto-stash: topic",
                        "branch":"topic","isPaseo":true
                    }]));
                    assert!(h.state.branch_switch.as_ref().unwrap().prompt.is_some());
                } else {
                    switch_branch(&mut h.state, "topic");
                    assert!(matches!(
                        h.request(),
                        SessionInboundMessage::CheckoutSwitchBranch(_)
                    ));
                    assert!(h.state.branch_switch.is_some());
                }
                h.state.fail_in_flight_sidebar_requests("offline");
                assert!(h.state.branch_switch.is_none());
                assert!(h.commands.try_recv().is_err());
                switch_branch(&mut h.state, "other");
                let SessionInboundMessage::CheckoutSwitchBranch(request) = h.request() else {
                    panic!()
                };
                assert_eq!(request.branch, "other");
            }
        }

        #[test]
        fn clean_switch_filters_out_other_branches_and_manual_stashes() {
            let mut h = Harness::new();
            open_branches(&mut h.state);
            let SessionInboundMessage::BranchSuggestions(query) = h.request() else {
                panic!()
            };
            h.reply(fixture_for(
                "branch_suggestions_response.json",
                &query.request_id,
            ));
            assert_eq!(
                h.state.base_refs.get().unwrap().as_ref().unwrap(),
                &["main"]
            );
            switch_branch(&mut h.state, "main");
            assert!(h.commands.try_recv().is_err());
            h.clean_switch(json!([
                {"index":0,"message":"WIP","branch":"topic","isPaseo":false},
                {"index":1,"message":"paseo-auto-stash: main","branch":"main","isPaseo":true}
            ]));
            assert!(h.state.branch_switch.is_none());
        }

        #[test]
        fn matching_stash_requires_confirmation_and_pops_git_index() {
            let mut h = Harness::new();
            h.clean_switch(json!([{"index":4,"message":"paseo-auto-stash: topic","branch":"topic","isPaseo":true}]));
            assert_eq!(
                h.state.branch_switch.as_ref().unwrap().prompt,
                Some(BranchStep::Restore(4))
            );
            assert!(h.commands.try_recv().is_err());
            confirm_branch(&mut h.state);
            let SessionInboundMessage::StashPop(pop) = h.request() else {
                panic!()
            };
            assert_eq!(pop.stash_index, 4);
            h.reply(fixture_for("stash_pop_response.json", &pop.request_id));
            h.refresh();
            assert!(h.state.branch_switch.is_none());
        }

        #[test]
        fn dirty_switch_saves_source_then_retries_without_restore() {
            let mut h = Harness::new();
            switch_branch(&mut h.state, "topic");
            let SessionInboundMessage::CheckoutSwitchBranch(request) = h.request() else {
                panic!()
            };
            h.reply(session(json!({"type":"checkout_switch_branch_response","payload":{
                "requestId":request.request_id,"cwd":request.cwd,"success":false,"branch":"topic",
                "error":{"code":"UNKNOWN","message":"Working directory has uncommitted changes."}
            }})));
            assert_eq!(
                h.state.branch_switch.as_ref().unwrap().prompt,
                Some(BranchStep::Save)
            );
            assert!(h.commands.try_recv().is_err());
            confirm_branch(&mut h.state);
            let SessionInboundMessage::StashSave(save) = h.request() else {
                panic!()
            };
            assert_eq!(save.branch.as_deref(), Some("main"));
            h.reply(fixture_for("stash_save_response.json", &save.request_id));
            h.refresh();
            let SessionInboundMessage::CheckoutSwitchBranch(retry) = h.request() else {
                panic!()
            };
            assert_eq!(retry.branch, "topic");
            assert!(
                h.reply(fixture_for(
                    "checkout_switch_branch_response.json",
                    &retry.request_id
                ))
                .is_none()
            );
            h.refresh();
            assert!(h.state.branch_switch.is_none());
        }
    }
}
