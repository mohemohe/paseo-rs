//! Who causes what the daemon asks its plugins (upstream `DaemonCaller`).
//!
//! The caller belongs to the running task. A task that works for the same caller must start with
//! [`spawn`] or [`spawn_blocking`], or plugins see the daemon itself.
use std::future::Future;

use futures_util::future::Either;
use paseo_core::LosslessJson;
use paseo_protocol::{DaemonPermission, OptionalNullable, UserMessageAuthor};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::task::JoinHandle;

use crate::router::SessionContext;
use crate::services::access;
use crate::services::clients::Peer;
use crate::services::password::AuthMethod;

pub(crate) type Metadata = Map<String, Value>;

tokio::task_local! {
    static CALLER: Caller;
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Caller {
    account: Account,
    origin: Origin,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct Account {
    id: String,
    service: bool,
    label: String,
    permissions: Vec<DaemonPermission>,
    metadata: Metadata,
    #[serde(skip)]
    avatar_revision: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Origin {
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schedule_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transport: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_metadata: Option<Metadata>,
}

impl Caller {
    fn service(id: &str, label: &str) -> Self {
        Self {
            account: Account {
                id: id.to_owned(),
                service: true,
                label: label.to_owned(),
                permissions: Vec::new(),
                metadata: Metadata::new(),
                avatar_revision: None,
            },
            origin: Origin::default(),
        }
    }

    /// The daemon itself.
    pub(crate) fn system() -> Self {
        Self::service("system", "System")
    }

    pub(crate) fn schedule(id: &str) -> Self {
        let mut caller = Self::service("schedule", "Schedule");
        caller.origin.schedule_id = Some(id.to_owned());
        caller
    }

    fn plugin(id: &str) -> Self {
        let mut caller = Self::service(&format!("plugin:{id}"), id);
        caller
            .account
            .metadata
            .insert("pluginId".to_owned(), json!(id));
        caller
    }

    /// How a queued message stores its sender (upstream `QueuedMessageSender`).
    pub(crate) fn to_sender(&self) -> Value {
        let mut sender = json!({"accountId": self.account.id});
        if self.account.service {
            sender["service"] = json!(true);
        } else {
            sender["label"] = json!(self.account.label);
            sender["avatarRevision"] = json!(self.account.avatar_revision);
        }
        if self.origin != Origin::default() {
            sender["origin"] = json!(self.origin);
        }
        sender["permissionCeiling"] = json!(self.account.permissions);
        sender
    }

    /// The daemon stands in for an account it does not know. Nobody keeps permissions that the
    /// account lost since.
    pub(crate) fn from_sender(
        sender: &Value,
        account: impl FnOnce(&str) -> Option<access::Account>,
    ) -> Self {
        let id = sender["accountId"].as_str().unwrap_or_default();
        let mut caller = match (sender["service"] == true, id) {
            (true, "system") => Self::system(),
            (true, "schedule") => Self::service(id, "Schedule"),
            (true, id) if let Some(plugin) = id.strip_prefix("plugin:") => Self::plugin(plugin),
            (service, id) => match account(id) {
                Some(account) if account.service == service => Self::account(account),
                _ => return Self::system(),
            },
        };
        let ceiling = Vec::deserialize(&sender["permissionCeiling"]).unwrap_or_default();
        if id.starts_with("plugin:") || ["system", "schedule"].contains(&id) {
            caller.account.permissions = ceiling;
        } else {
            caller
                .account
                .permissions
                .retain(|own| ceiling.contains(own));
        }
        caller.origin = Origin::deserialize(&sender["origin"]).unwrap_or_default();
        caller
    }

    /// A connection that no account stands behind yet.
    pub(crate) fn connecting() -> Self {
        let mut caller = Self::system();
        caller.origin.transport = Some("direct".to_owned());
        caller
    }

    /// Someone who connected directly.
    pub(crate) fn account(account: access::Account) -> Self {
        let mut caller = Self::owner(&account.permissions, None);
        caller.account = Account {
            id: account.id,
            service: account.service,
            label: account.label,
            permissions: account.permissions,
            metadata: account.metadata.into_iter().collect(),
            avatar_revision: account.avatar_revision,
        };
        caller
    }

    pub(crate) fn owner(permissions: &[DaemonPermission], session_id: Option<String>) -> Self {
        Self {
            account: Account {
                id: "owner".to_owned(),
                service: false,
                label: "Owner".to_owned(),
                permissions: permissions.to_vec(),
                metadata: Metadata::new(),
                avatar_revision: None,
            },
            origin: Origin {
                session_id,
                transport: Some("direct".to_owned()),
                ..Origin::default()
            },
        }
    }

    pub(crate) fn of(ctx: &SessionContext) -> Self {
        Self::session(ctx, &ctx.permissions())
    }

    /// [`Self::of`] for a session whose permissions are not in force yet.
    pub(crate) fn session(ctx: &SessionContext, permissions: &[DaemonPermission]) -> Self {
        let session_id = ctx.hosts.known_session_id().map(str::to_owned);
        let mut caller = Self::owner(permissions, session_id.clone());
        if let Some(account) = ctx.account() {
            caller = Self::account(account);
            caller.account.permissions = permissions.to_vec();
            caller.origin.session_id = session_id;
        }
        caller.origin.session_metadata = ctx
            .session_limits()
            .and_then(|limits| limits.borrow().session_metadata.clone());
        match ctx.known_auth_method() {
            Some(AuthMethod::Plugin) => {
                let client_id = ctx.known_client_id().unwrap_or_default();
                let plugin_id = client_id.strip_prefix("plugin:").unwrap_or(client_id);
                let permissions = std::mem::take(&mut caller.account.permissions);
                caller.account = Self::plugin(plugin_id).account;
                caller.account.permissions = permissions;
                caller.origin.transport = Some("plugin".to_owned());
            }
            Some(AuthMethod::LocalCredential) => {
                caller.origin.transport = Some("local_ipc".to_owned());
            }
            // It has no account of this daemon.
            Some(AuthMethod::Hub) => {
                let permissions = std::mem::take(&mut caller.account.permissions);
                caller.account = Self::system().account;
                caller.account.permissions = permissions;
                caller.origin.transport = Some("hub".to_owned());
            }
            _ => return caller.connected_from(ctx.peer),
        }
        caller
    }

    pub(crate) fn connected_from(mut self, peer: Peer) -> Self {
        match peer {
            Peer::Relay => self.origin.transport = Some("relay".to_owned()),
            Peer::Hub => self.origin.transport = Some("hub".to_owned()),
            Peer::LocalIpc | Peer::Ip(_) => {}
        }
        self
    }

    pub(crate) fn in_session(mut self, id: &str) -> Self {
        self.origin.session_id = Some(id.to_owned());
        self
    }

    /// The same caller with what plugins noted about the session.
    pub(crate) fn with_metadata(mut self, metadata: Option<Metadata>) -> Self {
        self.origin.session_metadata = metadata;
        self
    }

    /// The same caller, acting through an agent.
    pub(crate) fn with_agent(mut self, agent_id: &str) -> Self {
        self.origin.agent_id = Some(agent_id.to_owned());
        self
    }

    /// What two callers have in common, for work they cause together (upstream
    /// `intersectDaemonCallers`).
    pub(crate) fn intersect(self, other: &Self) -> Self {
        let mut permissions = self.account.permissions.clone();
        permissions.retain(|own| other.account.permissions.contains(own));
        let mut shared = if self.account.id == other.account.id {
            fn common<T: PartialEq>(left: Option<T>, right: &Option<T>) -> Option<T> {
                left.filter(|left| Some(left) == right.as_ref())
            }
            let (left, right) = (self.origin, &other.origin);
            Self {
                account: self.account,
                origin: Origin {
                    session_id: common(left.session_id, &right.session_id),
                    agent_id: common(left.agent_id, &right.agent_id),
                    schedule_id: common(left.schedule_id, &right.schedule_id),
                    transport: common(left.transport, &right.transport),
                    session_metadata: None,
                },
            }
        } else {
            Self::system()
        };
        shared.account.permissions = permissions;
        shared
    }
}

/// The person behind the running task, as the chat names whoever wrote a prompt.
pub(crate) fn current_author() -> Option<UserMessageAuthor> {
    author(&current()?.to_sender())
}

/// The person a queued message is from (upstream `toUserMessageAuthor`). Software is not named.
pub(crate) fn author(sender: &Value) -> Option<UserMessageAuthor> {
    let label = sender["label"].as_str().filter(|label| !label.is_empty())?;
    if sender["service"] == true || sender["origin"]["agentId"].is_string() {
        return None;
    }
    Some(UserMessageAuthor {
        account_id: sender["accountId"].as_str()?.to_owned(),
        label: label.to_owned(),
        avatar_revision: match sender.get("avatarRevision") {
            None => OptionalNullable::Missing,
            Some(revision) => revision.as_str().map_or(OptionalNullable::Null, |own| {
                OptionalNullable::Value(own.to_owned())
            }),
        },
    })
}

/// Who the running task works for. `None` is the daemon itself.
pub(crate) fn current() -> Option<Caller> {
    CALLER.try_with(Caller::clone).ok()
}

/// The current caller as the sender of a message that is about to wait in a queue.
pub(crate) fn current_sender() -> Option<LosslessJson> {
    current().map(|caller| LosslessJson::from_value(caller.to_sender()))
}

pub(crate) fn scope<F: Future>(caller: Caller, work: F) -> impl Future<Output = F::Output> {
    CALLER.scope(caller, work)
}

pub(crate) fn sync_scope<T>(caller: Caller, work: impl FnOnce() -> T) -> T {
    CALLER.sync_scope(caller, work)
}

/// `tokio::spawn` for a task that works for the current caller.
pub(crate) fn spawn<F>(work: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(carry(work))
}

/// `work` for the current caller, wherever it runs.
pub(crate) fn carry<F: Future>(work: F) -> impl Future<Output = F::Output> {
    carry_for(current(), work)
}

/// `work` for a caller, if anyone but the daemon causes it.
pub(crate) fn carry_for<F: Future>(
    caller: Option<Caller>,
    work: F,
) -> impl Future<Output = F::Output> {
    match caller {
        Some(caller) => Either::Left(CALLER.scope(caller, work)),
        None => Either::Right(work),
    }
}

/// `tokio::task::spawn_blocking` for a job that works for the current caller.
pub(crate) fn spawn_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> JoinHandle<T> {
    let caller = current();
    tokio::task::spawn_blocking(move || match caller {
        Some(caller) => CALLER.sync_scope(caller, work),
        None => work(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_work_belongs_to_what_its_callers_have_in_common() {
        use DaemonPermission::{DaemonRead, WorkspaceRead, WorkspaceWrite};
        let first = Caller::owner(&[DaemonRead, WorkspaceRead], Some("one".into()));
        let second = Caller::owner(&[WorkspaceRead, WorkspaceWrite], Some("two".into()));
        assert_eq!(
            serde_json::to_value(first.clone().intersect(&second)).unwrap(),
            json!({
                "account": {"id": "owner", "service": false, "label": "Owner",
                    "permissions": ["workspace.read"], "metadata": {}},
                "origin": {"transport": "direct"},
            })
        );
        assert_eq!(
            first.intersect(&Caller::schedule("nightly")),
            Caller::system()
        );
    }

    #[test]
    fn a_queued_message_keeps_its_sender() {
        let owner = Caller::owner(&[DaemonPermission::WorkspaceRead], Some("one".into()));
        let known = |id: &str| {
            (id == "owner").then(|| access::Account {
                id: id.to_owned(),
                service: false,
                label: "Owner".to_owned(),
                avatar_revision: None,
                permissions: vec![DaemonPermission::WorkspaceRead],
                metadata: Default::default(),
                created_at: String::new(),
                revoked: false,
            })
        };
        for caller in [
            owner.with_agent("a1"),
            Caller::schedule("nightly"),
            Caller::plugin("tools"),
            Caller::system().with_agent("a1"),
        ] {
            assert_eq!(Caller::from_sender(&caller.to_sender(), known), caller);
        }
        let widened = Caller::owner(&DaemonPermission::ALL, None).to_sender();
        assert_eq!(
            Caller::from_sender(&widened, known),
            Caller::owner(&[DaemonPermission::WorkspaceRead], None)
        );
        // The chat names people, also those whose account is gone.
        let stranger = json!({"accountId": "acc_1", "label": "Someone"});
        let named = author(&stranger).unwrap();
        assert_eq!((&*named.account_id, &*named.label), ("acc_1", "Someone"));
        assert_eq!(author(&widened).unwrap().account_id, "owner");
        for software in [
            Caller::system(),
            Caller::plugin("tools"),
            Caller::owner(&[], None).with_agent("a1"),
        ] {
            assert_eq!(author(&software.to_sender()), None);
        }
        assert_eq!(Caller::from_sender(&stranger, known), Caller::system());
    }

    #[tokio::test]
    async fn work_started_for_a_caller_keeps_it() {
        let caller = Caller::schedule("nightly").with_agent("a1");
        let seen = scope(caller.clone(), async {
            let task = spawn(async { current() }).await.unwrap();
            let job = spawn_blocking(current).await.unwrap();
            let plain = tokio::spawn(async { current() }).await.unwrap();
            (task, job, plain)
        })
        .await;
        assert_eq!(seen, (Some(caller.clone()), Some(caller), None));
        assert_eq!(current(), None);
    }
}
