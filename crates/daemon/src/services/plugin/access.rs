//! What plugins decide and hear about connections (upstream `access-policy` and `access-audit`).
use std::net::SocketAddr;
use std::time::Duration;

use paseo_plugin_runtime::PluginLogStream;
use paseo_protocol::{DaemonPermission, EntityMetadata, SessionScope};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::PluginService;
use super::caller::{self, Caller, Metadata};
use super::lifecycle;
use super::runtime_controller::worktree::{HOOK_TIMEOUT, WorktreeCall};
use crate::router::{SessionContext, iso8601_utc_from_unix_ms, unix_time_ms};
use crate::services::access::scope;
use crate::services::network_tunnel::Network;
use crate::services::password::AuthMethod;
use crate::services::workspace::iso8601_to_unix_ms;

const ADMIT: &str = "access.admit.before";
const AUTH_REQUIRED: &str = "plugin_auth_required";
const REASON_MAX: usize = 64;
const MESSAGE_MAX: usize = 400;
const ACTION_URL_MAX: usize = 2048;
const ACTION_LABEL_MAX: usize = 120;

#[derive(Debug, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Decision {
    Allow {
        permissions: Option<Vec<DaemonPermission>>,
        scope: Option<SessionScope>,
        expires_at: Option<String>,
        session_metadata: Option<Metadata>,
    },
    Deny {
        reason: Option<String>,
        message: Option<String>,
        action: Option<Action>,
    },
}

/// What an access authenticator says about a connection.
#[derive(Debug, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Answer {
    Abstain {},
    Authenticated {
        identity: Box<Identity>,
        permissions: Option<Vec<DaemonPermission>>,
        scope: Option<SessionScope>,
        expires_at: Option<String>,
        session_metadata: Option<Metadata>,
    },
    Challenge {
        reason: Option<String>,
        message: Option<String>,
        action: Option<Action>,
    },
    Rejected {
        reason: Option<String>,
        message: Option<String>,
        action: Option<Action>,
    },
}

/// Who a plugin says a connection is.
#[derive(Debug, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum Identity {
    Account {
        account_id: String,
    },
    /// Someone another service knows. The first sign-in creates the account.
    External {
        provider: String,
        subject: String,
        label: Option<String>,
        permissions: Option<Vec<DaemonPermission>>,
        service: Option<bool>,
        metadata: Option<EntityMetadata>,
    },
}

impl Identity {
    fn is_valid(&self) -> bool {
        let fits = |text: &str, max| (1..=max).contains(&text.encode_utf16().count());
        match self {
            Self::Account { account_id } => fits(account_id, 256),
            Self::External {
                provider,
                subject,
                label,
                ..
            } => {
                fits(provider, 128)
                    && fits(subject, 512)
                    && label.as_ref().is_none_or(|label| fits(label, 128))
            }
        }
    }
}

/// What an authenticator decided. `None` leaves the connection to the next one.
type Verdict = Option<Result<(Identity, Limits), Refusal>>;

/// Reads an answer. A limit that is `null` must not pass for one that was left out.
fn parse<T: DeserializeOwned>(answer: Value) -> Result<T, String> {
    fn null_field(value: &Value) -> Option<&str> {
        value.as_object()?.iter().find_map(|(name, value)| {
            if value.is_null() {
                return Some(name.as_str());
            }
            let free = matches!(name.as_str(), "metadata" | "sessionMetadata");
            (!free).then(|| null_field(value)).flatten()
        })
    }
    if let Some(name) = null_field(&answer) {
        return Err(format!("{name} is null"));
    }
    serde_json::from_value(answer).map_err(|error| error.to_string())
}

/// The error is an answer that makes no sense.
fn verdict(answer: Option<Value>) -> Result<Verdict, String> {
    let answer = parse(answer.unwrap_or_default())
        .map_err(|error| format!("Invalid authenticator result: {error}"))?;
    let refuse = |default, reason, message, action| {
        Refusal::from_plugin(default, reason, message, action)
            .map(|refusal| Some(Err(refusal)))
            .map_err(|error| format!("Invalid authenticator result: {error}"))
    };
    match answer {
        Answer::Abstain {} => Ok(None),
        Answer::Authenticated {
            identity,
            permissions,
            scope,
            expires_at,
            session_metadata,
        } => {
            if !identity.is_valid() {
                return Err("Invalid authenticator result: identity".to_owned());
            }
            let limits = Limits::from_plugin(permissions, scope, expires_at, session_metadata)?;
            Ok(Some(Ok((*identity, limits))))
        }
        Answer::Challenge {
            reason,
            message,
            action,
        } => refuse(AUTH_REQUIRED, reason, message, action),
        Answer::Rejected {
            reason,
            message,
            action,
        } => refuse("access_denied", reason, message, action),
    }
}

/// What the client offers instead of the connection.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Action {
    #[serde(rename = "type")]
    kind: OpenUrl,
    url: String,
    label: Option<String>,
}

#[derive(Debug, Deserialize)]
enum OpenUrl {
    #[serde(rename = "open_url")]
    OpenUrl,
}

impl Action {
    /// Only web pages: a plugin must not make a client open anything else.
    fn safe(self) -> Option<Value> {
        let OpenUrl::OpenUrl = self.kind;
        let url = self.url.trim();
        let (scheme, rest) = url.split_once("://")?;
        if url.len() > ACTION_URL_MAX
            || !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
            || rest.is_empty()
            || rest.starts_with(['/', '?', '#'])
            || url.contains(|c: char| c.is_whitespace() || c.is_control())
        {
            return None;
        }
        let mut action = json!({"type": "open_url", "url": url});
        if let Some(label) = self
            .label
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty())
        {
            action["label"] = json!(label.chars().take(ACTION_LABEL_MAX).collect::<String>());
        }
        Some(action)
    }
}

/// The limits plugins put on a session. They stay when the session is resumed.
#[derive(Clone, Debug, Default)]
pub(crate) struct Limits {
    permissions: Option<Vec<DaemonPermission>>,
    pub(crate) scope: Option<SessionScope>,
    /// Unix milliseconds.
    expires_at: Option<i64>,
    pub(crate) session_metadata: Option<Metadata>,
}

impl Limits {
    fn from_plugin(
        permissions: Option<Vec<DaemonPermission>>,
        scope: Option<SessionScope>,
        expires_at: Option<String>,
        session_metadata: Option<Metadata>,
    ) -> Result<Self, String> {
        let expires_at = expires_at
            .map(|raw| {
                iso8601_to_unix_ms(&raw)
                    .ok_or_else(|| format!("Invalid expiresAt timestamp: {raw}"))
            })
            .transpose()?;
        Ok(Self {
            permissions,
            scope: scope.map(scope::normalize),
            expires_at,
            session_metadata,
        })
    }

    /// Adds later limits (upstream `mergeAdmissionLimits`). Nothing ever widens.
    pub(crate) fn merge(&mut self, next: Self) {
        self.permissions = match (self.permissions.take(), next.permissions) {
            (Some(mut own), Some(next)) => {
                own.retain(|permission| next.contains(permission));
                Some(own)
            }
            (own, next) => own.or(next),
        };
        self.scope = match (self.scope.take(), next.scope) {
            (Some(own), Some(next)) => Some(scope::intersect(own, next)),
            (own, next) => own.or(next),
        };
        self.expires_at = match (self.expires_at, next.expires_at) {
            (Some(own), Some(next)) => Some(own.min(next)),
            (own, next) => own.or(next),
        };
        if let Some(metadata) = next.session_metadata {
            self.session_metadata
                .get_or_insert_default()
                .extend(metadata);
        }
    }

    pub(crate) fn allows(&self, permission: &DaemonPermission) -> bool {
        self.permissions
            .as_ref()
            .is_none_or(|allowed| allowed.contains(permission))
    }

    /// `expires_at` on the clock of the timers.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        const FAR: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);
        let left = self.expires_at?.saturating_sub(unix_time_ms());
        Some(Instant::now() + Duration::from_millis(left.try_into().unwrap_or(0)).min(FAR))
    }

    pub(crate) fn expired(&self) -> bool {
        self.expires_at.is_some_and(|at| at <= unix_time_ms())
    }
}

/// Who asks for a session.
pub(crate) struct Connecting {
    pub(crate) account: Caller,
    pub(crate) method: AuthMethod,
    /// The device they signed in with.
    pub(crate) credential_id: Option<String>,
    /// The session they resume.
    pub(crate) session_id: Option<String>,
}

/// What a connection may do.
#[derive(Debug)]
pub(crate) struct Admission {
    pub(crate) permissions: Vec<DaemonPermission>,
    pub(crate) limits: Limits,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Refusal {
    /// The HTTP status: whether signing in would help.
    pub(crate) status: u16,
    pub(crate) reason: String,
    pub(crate) message: Option<String>,
    pub(crate) action: Option<Box<Value>>,
}

impl Refusal {
    fn new(reason: &str, message: impl Into<String>) -> Self {
        Self {
            status: 401,
            reason: reason.to_owned(),
            message: Some(message.into()),
            action: None,
        }
    }

    fn from_plugin(
        default: &str,
        reason: Option<String>,
        message: Option<String>,
        action: Option<Action>,
    ) -> Result<Self, String> {
        let length = |text: &Option<String>| text.as_ref().map(|text| text.encode_utf16().count());
        if length(&reason).is_some_and(|length| !(1..=REASON_MAX).contains(&length))
            || length(&message).is_some_and(|length| length > MESSAGE_MAX)
        {
            return Err("the refusal is too long".to_owned());
        }
        Ok(Self {
            status: if default == AUTH_REQUIRED { 401 } else { 403 },
            reason: reason.unwrap_or_else(|| default.to_owned()),
            message,
            action: action.and_then(Action::safe).map(Box::new),
        })
    }
}

impl Admission {
    /// Applies the answers of one plugin. The outer error is a plugin that answered nonsense;
    /// none of its answers count then.
    fn narrow(&mut self, answers: Vec<Value>) -> Result<Result<(), Refusal>, String> {
        let mut limits = self.limits.clone();
        for answer in answers {
            let decision =
                parse(answer).map_err(|error| format!("Invalid {ADMIT} decision: {error}"))?;
            match decision {
                Decision::Allow {
                    permissions,
                    scope,
                    expires_at,
                    session_metadata,
                } => limits.merge(Limits::from_plugin(
                    permissions,
                    scope,
                    expires_at,
                    session_metadata,
                )?),
                Decision::Deny {
                    reason,
                    message,
                    action,
                } => {
                    return Refusal::from_plugin("access_denied", reason, message, action)
                        .map(Err)
                        .map_err(|error| format!("Invalid {ADMIT} decision: {error}"));
                }
            }
        }
        self.limit(limits);
        Ok(Ok(()))
    }

    fn limit(&mut self, limits: Limits) {
        self.limits.merge(limits);
        if let Some(allowed) = &self.limits.permissions {
            self.permissions.retain(|own| allowed.contains(own));
        }
    }

    /// Adds the limits of the session the connection resumes.
    pub(crate) fn resume(mut self, session: Limits) -> Self {
        let own = std::mem::replace(&mut self.limits, session);
        self.limit(own);
        self
    }

    /// Without a limit.
    pub(crate) fn unlimited(permissions: Vec<DaemonPermission>) -> Self {
        Self {
            permissions,
            limits: Limits::default(),
        }
    }
}

/// What a client reaches the daemon with.
pub(crate) enum Via<'a> {
    /// A session, and the address it came in on.
    Session(&'a Network, Option<SocketAddr>),
    Relay,
    Http,
}

impl Via<'_> {
    async fn transport(&self) -> &'static str {
        match self {
            Self::Session(network, Some(endpoint)) if network.is_tailscale(*endpoint).await => {
                "tailscale"
            }
            Self::Session(..) => "direct",
            Self::Relay => "relay",
            Self::Http => "http",
        }
    }
}

impl PluginService {
    /// Asks the access authenticators who a connection is. `None` when none of them knows it.
    /// `connection` lacks only the transport.
    pub(crate) async fn authenticate(
        &self,
        via: Via<'_>,
        mut connection: Value,
    ) -> Result<Option<(Identity, Limits)>, Refusal> {
        let call = WorktreeCall::Authenticate;
        if !self.runtime.required.pending() && self.runtime.workers_for(call).is_empty() {
            return Ok(None);
        }
        self.runtime
            .required
            .ready()
            .await
            .map_err(|error| Refusal::new(AUTH_REQUIRED, error))?;
        connection["transport"] = json!(via.transport().await);
        for (id, worker) in self.runtime.workers_for(call) {
            for authenticator in worker.capabilities().access_authenticators {
                let payload = json!({"authenticatorId": authenticator, "connection": connection});
                let (plugin, worker) = (id.clone(), worker.clone());
                let answer = tokio::task::spawn_blocking(move || {
                    worker.invoke(&plugin, call, payload, HOOK_TIMEOUT)
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
                let error = match answer.and_then(verdict) {
                    Ok(None) => continue,
                    Ok(Some(verdict)) => {
                        let (identity, limits) = verdict?;
                        // An old sign-in must not change the account.
                        if limits.expired() {
                            return Err(Refusal::new(AUTH_REQUIRED, "Session expired"));
                        }
                        return Ok(Some((identity, limits)));
                    }
                    Err(error) => error,
                };
                self.runtime.append_log(
                    &id,
                    PluginLogStream::Stderr,
                    format!("Access authenticator {authenticator} failed: {error}"),
                );
                if self.daemon_config.requires_plugin(&id).await {
                    return Err(Refusal::new(
                        AUTH_REQUIRED,
                        "Required access authenticator failed",
                    ));
                }
            }
        }
        Ok(None)
    }

    /// Asks the plugins whether an authenticated connection may have a session, and with what
    /// limits. `admission` is what it has so far.
    pub(crate) async fn admit(
        &self,
        via: Via<'_>,
        connecting: Connecting,
        mut admission: Admission,
    ) -> Result<Admission, Refusal> {
        let Connecting {
            account,
            method,
            credential_id,
            session_id,
        } = connecting;
        if !self.runtime.may_decide(ADMIT) {
            return Ok(admission);
        }
        self.runtime
            .required
            .ready()
            .await
            .map_err(|error| Refusal::new(AUTH_REQUIRED, error))?;
        let transport = via.transport().await;
        let caller = match &session_id {
            Some(session_id) => account.in_session(session_id),
            None => account,
        };
        let caller = caller.with_metadata(admission.limits.session_metadata.clone());
        for (id, worker) in self.runtime.workers_for(WorktreeCall::Hook(ADMIT)) {
            let mut request = json!({
                "authMethod": method.name(),
                "transport": transport,
                "credentialId": credential_id,
                "resumed": session_id.is_some(),
                "permissions": admission.permissions,
            });
            if let Some(session_id) = &session_id {
                request["sessionId"] = json!(session_id);
            }
            if let Some(scope) = &admission.limits.scope {
                request["scope"] = json!(scope);
            }
            if let Some(at) = admission.limits.expires_at {
                request["expiresAt"] = json!(iso8601_utc_from_unix_ms(at));
            }
            if let Some(metadata) = &admission.limits.session_metadata {
                request["sessionMetadata"] = json!(metadata);
            }
            let asked = self
                .runtime
                .ask::<Value>(&id, worker, ADMIT, json!({"request": request}));
            let answers = caller::scope(caller.clone(), asked).await;
            match answers.and_then(|answers| admission.narrow(answers)) {
                Ok(outcome) => outcome?,
                Err(error) => {
                    self.runtime.log_hook_failure(&id, ADMIT, &error);
                    if self.daemon_config.requires_plugin(&id).await {
                        return Err(Refusal::new(
                            AUTH_REQUIRED,
                            "Required access admission hook failed",
                        ));
                    }
                }
            }
        }
        if admission.limits.expired() {
            return Err(Refusal::new(AUTH_REQUIRED, "Session expired"));
        }
        Ok(admission)
    }

    pub(crate) fn admitted(&self, ctx: &SessionContext, resumed: bool) {
        self.tell(Caller::of(ctx), "access.admit.after", || {
            json!({
                "outcome": "admitted",
                "authMethod": ctx.auth_method().name(),
                "sessionId": ctx.hosts.session_id(),
                "credentialId": ctx.credential_id(),
                "resumed": resumed,
            })
        });
    }

    pub(crate) fn rejected(&self, method: &str, reason: &str) {
        self.tell(
            Caller::connecting(),
            "access.admit.after",
            || json!({"outcome": "rejected", "authMethod": method, "reason": reason}),
        );
    }

    /// `requirement` is what the session lacks.
    pub(crate) fn denied(
        &self,
        ctx: &SessionContext,
        operation: &str,
        requirement: Value,
        reason: &str,
    ) {
        self.tell(Caller::of(ctx), "access.denied.after", || {
            json!({
                "operation": operation,
                "requirement": requirement,
                "reason": reason,
            })
        });
    }

    fn tell(&self, caller: Caller, hook: &'static str, payload: impl FnOnce() -> Value) {
        caller::sync_scope(caller, || self.runtime.emit(hook, payload));
    }
}

/// `reason` is `disconnect`, `evicted`, `revoked` or `policy_changed`. Needs a Tokio runtime.
pub(crate) fn session_closed(
    home: &std::path::Path,
    caller: Caller,
    session_id: &str,
    reason: &'static str,
) {
    caller::sync_scope(caller, || {
        lifecycle::emit(
            home,
            "access.session.close.after",
            || json!({"sessionId": session_id, "reason": reason}),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use DaemonPermission::{DaemonRead, WorkspaceRead, WorkspaceWrite};

    fn admission() -> Admission {
        Admission::unlimited(vec![DaemonRead, WorkspaceRead])
    }

    #[test]
    fn answers_only_narrow_a_session() {
        let mut session = admission();
        session
            .narrow(vec![
                json!({"type": "allow", "permissions": ["workspace.read", "workspace.write"],
                    "expiresAt": "2030-01-02T00:00:00Z", "sessionMetadata": {"a": 1, "b": 1}}),
                json!({"type": "allow", "expiresAt": "2031-01-01T00:00:00.000Z",
                    "sessionMetadata": {"b": 2}}),
            ])
            .unwrap()
            .unwrap();
        assert_eq!(session.permissions, [WorkspaceRead]);
        assert!(!session.permissions.contains(&WorkspaceWrite));
        assert_eq!(
            session
                .limits
                .expires_at
                .map(iso8601_utc_from_unix_ms)
                .as_deref(),
            Some("2030-01-02T00:00:00.000Z")
        );
        assert_eq!(
            Value::Object(session.limits.session_metadata.unwrap()),
            json!({"a": 1, "b": 2})
        );
    }

    #[test]
    fn scopes_only_narrow() {
        let mut session = admission();
        session
            .narrow(vec![
                json!({"type": "allow", "scope": {"workspaceIds": ["w1", "w2"]}}),
                json!({"type": "allow", "scope": {"workspaceIds": ["w2", "w3"], "projectIds": []}}),
            ])
            .unwrap()
            .unwrap();
        assert_eq!(
            json!(session.limits.scope),
            json!({"projectIds": [], "workspaceIds": ["w2"]})
        );
    }

    #[test]
    fn a_resumed_session_keeps_its_limits() {
        let mut first = admission();
        first
            .narrow(vec![
                json!({"type": "allow", "permissions": ["workspace.read"],
                "expiresAt": "2030-01-02T00:00:00Z", "sessionMetadata": {"a": 1, "b": 1}}),
            ])
            .unwrap()
            .unwrap();
        let mut second = admission();
        second
            .narrow(vec![json!({"type": "allow", "sessionMetadata": {"b": 2}})])
            .unwrap()
            .unwrap();
        let second = second.resume(first.limits.clone());
        assert_eq!(second.permissions, [WorkspaceRead]);
        assert_eq!(second.limits.expires_at, first.limits.expires_at);
        assert_eq!(
            Value::Object(second.limits.session_metadata.unwrap()),
            json!({"a": 1, "b": 2})
        );
    }

    #[test]
    fn a_refusal_carries_only_a_web_page() {
        let refuse = |answer: Value| admission().narrow(vec![answer]).unwrap().unwrap_err();
        assert_eq!(
            refuse(json!({"type": "deny", "message": "Sign in first",
                "action": {"type": "open_url", "url": " https://example.com/in ", "label": " "}})),
            Refusal {
                status: 403,
                reason: "access_denied".into(),
                message: Some("Sign in first".into()),
                action: Some(Box::new(
                    json!({"type": "open_url", "url": "https://example.com/in"}),
                )),
            }
        );
        for url in [
            "javascript:alert(1)",
            "file:///etc/hosts",
            "https://",
            "https:///x",
        ] {
            let refusal = refuse(json!({"type": "deny", "reason": "sso",
                "action": {"type": "open_url", "url": url}}));
            assert_eq!((refusal.reason.as_str(), refusal.action), ("sso", None));
        }
    }

    #[test]
    fn an_authenticator_names_an_account_or_refuses() {
        let decide = |answer: Value| verdict(Some(answer));
        assert!(decide(json!({"type": "abstain"})).unwrap().is_none());
        let identity = json!({"type": "external", "provider": "idp", "subject": "alice"});
        let (known, limits) = decide(json!({"type": "authenticated", "identity": identity,
            "permissions": ["daemon.read"], "expiresAt": "2030-01-02T00:00:00Z",
            "sessionMetadata": {"team": null}}))
        .unwrap()
        .unwrap()
        .unwrap();
        assert!(matches!(known, Identity::External { subject, .. } if subject == "alice"));
        assert_eq!(limits.permissions, Some(vec![DaemonRead]));
        assert!(limits.expires_at.is_some());
        for (kind, reason) in [("challenge", AUTH_REQUIRED), ("rejected", "access_denied")] {
            let refusal = decide(json!({"type": kind, "action":
                {"type": "open_url", "url": "javascript:alert(1)"}}))
            .unwrap()
            .unwrap()
            .unwrap_err();
            assert_eq!((refusal.reason.as_str(), refusal.action), (reason, None));
        }
        for nonsense in [
            Value::Null,
            json!({"type": "abstain", "why": "x"}),
            json!({"type": "authenticated"}),
            json!({"type": "authenticated", "identity": {"type": "account", "accountId": ""}}),
            json!({"type": "authenticated", "identity": identity, "expiresAt": "soon"}),
            json!({"type": "authenticated", "identity": identity, "permissions": null}),
            json!({"type": "authenticated", "identity": identity, "scope": {"projectIds": null}}),
            json!({"type": "rejected", "reason": ""}),
        ] {
            assert!(decide(nonsense.clone()).is_err(), "{nonsense}");
        }
    }

    #[test]
    fn a_plugin_that_answers_nonsense_changes_nothing() {
        for answer in [
            json!({"type": "maybe"}),
            json!({"type": "allow", "permission": []}),
            json!({"type": "allow", "permissions": ["everything"]}),
            json!({"type": "allow", "permissions": null}),
            json!({"type": "allow", "expiresAt": "tomorrow"}),
            json!({"type": "allow", "scope": {"workspaceIds": [""]}}),
            json!({"type": "deny", "reason": ""}),
            json!({"type": "deny", "message": "x".repeat(401)}),
        ] {
            let mut session = admission();
            let narrowed = json!({"type": "allow", "permissions": []});
            session
                .narrow(vec![narrowed, answer.clone()])
                .expect_err(&answer.to_string());
            assert_eq!(session.permissions, [DaemonRead, WorkspaceRead]);
        }
    }
}
