//! What plugins decide and hear about connections (upstream `access-policy` and `access-audit`).
use std::net::SocketAddr;
use std::time::Duration;

use paseo_protocol::{DaemonPermission, SessionScope};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::PluginService;
use super::caller::{self, Caller, Metadata};
use super::lifecycle;
use super::runtime_controller::worktree::WorktreeCall;
use crate::router::{SessionContext, iso8601_utc_from_unix_ms, unix_time_ms};
use crate::services::access::scope;
use crate::services::network_tunnel::Network;
use crate::services::password::AuthMethod;
use crate::services::workspace::iso8601_to_unix_ms;

const ADMIT: &str = "access.admit.before";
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
    pub(crate) reason: String,
    pub(crate) message: Option<String>,
    pub(crate) action: Option<Value>,
}

impl Refusal {
    fn new(reason: &str, message: impl Into<String>) -> Self {
        Self {
            reason: reason.to_owned(),
            message: Some(message.into()),
            action: None,
        }
    }
}

impl Admission {
    /// Applies the answers of one plugin. The outer error is a plugin that answered nonsense;
    /// none of its answers count then.
    fn narrow(&mut self, answers: Vec<Value>) -> Result<Result<(), Refusal>, String> {
        let mut limits = self.limits.clone();
        for answer in answers {
            let decision = serde_json::from_value(answer)
                .map_err(|error| format!("Invalid {ADMIT} decision: {error}"))?;
            match decision {
                Decision::Allow {
                    permissions,
                    scope,
                    expires_at,
                    session_metadata,
                } => {
                    let expires_at = expires_at
                        .map(|raw| {
                            iso8601_to_unix_ms(&raw)
                                .ok_or_else(|| format!("Invalid expiresAt timestamp: {raw}"))
                        })
                        .transpose()?;
                    limits.merge(Limits {
                        permissions,
                        scope: scope.map(scope::normalize),
                        expires_at,
                        session_metadata,
                    });
                }
                Decision::Deny {
                    reason,
                    message,
                    action,
                } => {
                    let length = |text: &Option<String>| {
                        text.as_ref().map(|text| text.encode_utf16().count())
                    };
                    if length(&reason).is_some_and(|length| !(1..=REASON_MAX).contains(&length))
                        || length(&message).is_some_and(|length| length > MESSAGE_MAX)
                    {
                        return Err(format!("Invalid {ADMIT} decision: the refusal is too long"));
                    }
                    return Ok(Err(Refusal {
                        reason: reason.unwrap_or_else(|| "access_denied".to_owned()),
                        message,
                        action: action.and_then(Action::safe),
                    }));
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

impl PluginService {
    /// Asks the plugins whether an authenticated connection may have a session, and with what
    /// limits. `endpoint` is the address it came in on.
    pub(crate) async fn admit(
        &self,
        network: &Network,
        endpoint: Option<SocketAddr>,
        connecting: Connecting,
        permissions: Vec<DaemonPermission>,
    ) -> Result<Admission, Refusal> {
        let Connecting {
            account,
            method,
            credential_id,
            session_id,
        } = connecting;
        let mut admission = Admission::unlimited(permissions);
        if !self.runtime.may_decide(ADMIT) {
            return Ok(admission);
        }
        self.runtime
            .required
            .ready()
            .await
            .map_err(|error| Refusal::new("plugin_auth_required", error))?;
        let transport = match endpoint {
            Some(endpoint) if network.is_tailscale(endpoint).await => "tailscale",
            _ => "direct",
        };
        let caller = match &session_id {
            Some(session_id) => account.in_session(session_id),
            None => account,
        };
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
                            "plugin_auth_required",
                            "Required access admission hook failed",
                        ));
                    }
                }
            }
        }
        if admission.limits.expired() {
            return Err(Refusal::new("plugin_auth_required", "Session expired"));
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
                reason: "access_denied".into(),
                message: Some("Sign in first".into()),
                action: Some(json!({"type": "open_url", "url": "https://example.com/in"})),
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
    fn a_plugin_that_answers_nonsense_changes_nothing() {
        for answer in [
            json!({"type": "maybe"}),
            json!({"type": "allow", "permission": []}),
            json!({"type": "allow", "permissions": ["everything"]}),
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
