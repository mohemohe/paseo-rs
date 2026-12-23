//! Clients that do not advertise `projectless_workspaces` drop a whole message over a null
//! project, so workspaces without one are left out of what they receive
//! (upstream `workspace-projectless-compat.ts`).

use paseo_protocol::workspace::{CreationSnapshot, WorkspaceUpdateKind};
use paseo_protocol::{
    AgentUpdatePayload, OptionalNullable, RequiredNullable, SessionOutboundMessage,
    WorkspaceDescriptor,
};

const NEWER_CLIENT: &str = "Projectless workspaces require a newer client";

fn hidden(workspace: &WorkspaceDescriptor) -> bool {
    workspace.project_id.is_null()
}

fn hide_creation(snapshot: &mut CreationSnapshot) {
    if snapshot.workspace.as_deref().is_some_and(hidden) {
        snapshot.workspace = None;
        snapshot.agent = None;
    }
}

pub(crate) fn hide(message: &mut SessionOutboundMessage) {
    use SessionOutboundMessage as Message;
    match message {
        Message::WorkspaceUpdate { payload } => {
            if let WorkspaceUpdateKind::Upsert {
                subscription_id,
                workspace,
                generation,
                seq,
            } = &mut **payload
                && hidden(workspace)
            {
                **payload = WorkspaceUpdateKind::Remove {
                    subscription_id: subscription_id.take(),
                    id: std::mem::take(&mut workspace.id),
                    empty_project: None,
                    removed_project_id: None,
                    generation: generation.take(),
                    seq: *seq,
                };
            }
        }
        Message::AgentUpdate { payload } => {
            if let AgentUpdatePayload::Upsert {
                subscription_id,
                agent,
                project: OptionalNullable::Null,
                generation,
                seq,
            } = &mut **payload
            {
                **payload = AgentUpdatePayload::Remove {
                    subscription_id: subscription_id.take(),
                    agent_id: std::mem::take(&mut agent.id),
                    generation: generation.take(),
                    seq: *seq,
                };
            }
        }
        Message::FetchWorkspacesResponse { payload } => {
            payload.entries.retain(|workspace| !hidden(workspace));
        }
        Message::FetchWorkspaceResponse { payload } => {
            if payload.workspace.as_option().is_some_and(hidden) {
                payload.workspace = RequiredNullable::null();
            }
        }
        Message::OpenProjectResponse { payload } => {
            if payload.workspace.as_option().is_some_and(hidden) {
                payload.workspace = RequiredNullable::null();
                payload.error.0.get_or_insert_with(|| NEWER_CLIENT.into());
            }
        }
        Message::WorkspaceArchiveListResponse { payload } => {
            payload
                .workspaces
                .retain(|workspace| !workspace.project_id.is_null());
        }
        Message::FetchAgentsResponse { payload } => {
            payload.entries.retain(|entry| !entry.project.is_null());
        }
        Message::FetchAgentHistoryResponse { payload } => {
            payload.entries.retain(|entry| !entry.project.is_null());
        }
        Message::WorkspaceCreateResponse { payload } => {
            if payload.workspace.as_option().is_some_and(|w| hidden(w)) {
                payload.workspace = RequiredNullable::null();
                payload.agent = None;
                payload.error.0.get_or_insert_with(|| NEWER_CLIENT.into());
            }
            payload.creation.iter_mut().for_each(hide_creation);
        }
        Message::AgentCreateResponse { payload } => {
            payload.creation.iter_mut().for_each(hide_creation);
        }
        Message::CreationSubscribeResponse { payload } => {
            payload.snapshot.0.iter_mut().for_each(hide_creation);
        }
        Message::WorkspaceCreateUpdate { payload } | Message::AgentCreateUpdate { payload } => {
            hide_creation(&mut payload.snapshot);
        }
        _ => {}
    }
}
