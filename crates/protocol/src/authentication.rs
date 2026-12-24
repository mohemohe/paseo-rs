//! Sign-ins that plugins share on a host.
use crate::json::deserialize_optional_nonnull as opt;
use serde::{Deserialize, Deserializer, Serialize, de::Error};

/// A string of `MIN` to `MAX` UTF-16 code units.
fn text<'de, D: Deserializer<'de>, const MIN: usize, const MAX: usize>(
    deserializer: D,
) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    let length = value.encode_utf16().count();
    if length < MIN {
        return Err(D::Error::custom("expected a nonempty string"));
    }
    if length > MAX {
        return Err(D::Error::custom(format!(
            "string exceeds {MAX} UTF-16 code units"
        )));
    }
    Ok(value)
}

fn optional_text<'de, D: Deserializer<'de>, const MIN: usize, const MAX: usize>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    text::<D, MIN, MAX>(deserializer).map(Some)
}

fn nonempty<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    text::<D, 1, { usize::MAX }>(deserializer)
}

fn optional_nonempty<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    nonempty(deserializer).map(Some)
}

fn web_url<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = text::<D, 0, 4096>(deserializer)?;
    let scheme = value.split_once("://").map(|(scheme, _)| scheme);
    if !scheme.is_some_and(|scheme| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    }) {
        return Err(D::Error::custom("expected an http(s) URL"));
    }
    Ok(value)
}

fn actions<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<AuthAction>, D::Error> {
    let actions = Vec::deserialize(deserializer)?;
    if actions.len() > 8 {
        return Err(D::Error::custom("expected at most 8 actions"));
    }
    Ok(actions)
}

fn methods<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<AuthMethod>, D::Error> {
    let methods = Vec::<AuthMethod>::deserialize(deserializer)?;
    if methods.is_empty() {
        return Err(D::Error::custom("expected at least one method"));
    }
    Ok(methods)
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthSignInReason {
    Missing,
    Expired,
    Rejected,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthConnectedVia {
    Login,
    EnvOverride,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AuthStatus {
    Connected {
        #[serde(
            default,
            deserialize_with = "optional_text::<_, 0, 256>",
            skip_serializing_if = "Option::is_none"
        )]
        account_label: Option<String>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        via: Option<AuthConnectedVia>,
        #[serde(
            default,
            deserialize_with = "optional_text::<_, 1, 128>",
            skip_serializing_if = "Option::is_none"
        )]
        env_key: Option<String>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        expires_at: Option<String>,
    },
    SignInRequired {
        reason: AuthSignInReason,
    },
    Error {
        #[serde(deserialize_with = "text::<_, 0, 1024>")]
        message: String,
    },
    Unavailable {
        #[serde(deserialize_with = "text::<_, 0, 1024>")]
        message: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuthAction {
    OpenUrl {
        #[serde(deserialize_with = "web_url")]
        url: String,
        #[serde(deserialize_with = "text::<_, 0, 256>")]
        label: String,
    },
    ShowCode {
        #[serde(deserialize_with = "text::<_, 0, 512>")]
        code: String,
        #[serde(deserialize_with = "text::<_, 0, 1024>")]
        instruction: String,
    },
    CopyCommand {
        #[serde(deserialize_with = "text::<_, 1, 2048>")]
        command: String,
        #[serde(deserialize_with = "text::<_, 1, 256>")]
        label: String,
    },
}

/// What the person has to do next to sign in.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthStep {
    #[serde(deserialize_with = "text::<_, 0, 2048>")]
    pub message: String,
    #[serde(deserialize_with = "actions")]
    pub actions: Vec<AuthAction>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthPrompt {
    pub id: String,
    #[serde(deserialize_with = "text::<_, 0, 256>")]
    pub label: String,
    pub secret: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthAttemptState {
    Starting,
    Waiting,
    Finishing,
    Succeeded,
    Failed,
    Cancelled,
    Expired,
}

/// One try to sign in to a source.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthAttempt {
    pub id: String,
    pub source_id: String,
    pub method_id: String,
    pub state: AuthAttemptState,
    pub deadline: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub step: Option<AuthStep>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub prompt: Option<AuthPrompt>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthMethod {
    #[serde(deserialize_with = "nonempty")]
    pub id: String,
    #[serde(deserialize_with = "nonempty")]
    pub label: String,
}

/// A source as its plugin registers it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthSourceMetadata {
    #[serde(deserialize_with = "nonempty")]
    pub id: String,
    #[serde(deserialize_with = "text::<_, 1, 256>")]
    pub label: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon: Option<String>,
    #[serde(
        default,
        deserialize_with = "optional_nonempty",
        skip_serializing_if = "Option::is_none"
    )]
    pub credential_type: Option<String>,
    #[serde(deserialize_with = "methods")]
    pub methods: Vec<AuthMethod>,
    pub supports_revoke: bool,
}

/// An account of a service that a plugin signs in to, for other plugins too.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthSource {
    #[serde(flatten)]
    pub metadata: AuthSourceMetadata,
    pub status: AuthStatus,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationListSourcesRequestPayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscribe: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationListSourcesResponsePayload {
    pub request_id: String,
    pub sources: Vec<AuthSource>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationStartRequestPayload {
    pub request_id: String,
    pub source_id: String,
    pub method_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_local_client: Option<bool>,
}

/// Names an attempt: `authentication.observe_attempt.request` and `authentication.cancel.request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationAttemptRequestPayload {
    pub request_id: String,
    pub attempt_id: String,
}

/// Names a source: `authentication.disconnect.request` and `authentication.revoke.request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationSourceRequestPayload {
    pub request_id: String,
    pub source_id: String,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationInputRequestPayload {
    pub request_id: String,
    pub attempt_id: String,
    pub prompt_id: String,
    #[serde(deserialize_with = "text::<_, 0, 16384>")]
    pub value: String,
}

impl std::fmt::Debug for AuthenticationInputRequestPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The value can be a password.
        f.debug_struct("AuthenticationInputRequestPayload")
            .field("request_id", &self.request_id)
            .field("attempt_id", &self.attempt_id)
            .field("prompt_id", &self.prompt_id)
            .finish_non_exhaustive()
    }
}

/// The answer to `authentication.start.request` and `authentication.input.request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationAttemptResponsePayload {
    pub request_id: String,
    pub attempt: AuthAttempt,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationObserveAttemptResponsePayload {
    pub request_id: String,
    pub attempt: AuthAttempt,
    pub subscription_id: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthCancelOutcome {
    Cancelled,
    TooLate,
    Terminal,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationCancelResponsePayload {
    pub request_id: String,
    pub attempt: AuthAttempt,
    pub outcome: AuthCancelOutcome,
}

/// The answer to `authentication.disconnect.request` and `authentication.revoke.request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationDoneResponsePayload {
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationSourcesUpdatePayload {
    pub subscription_id: String,
    pub sources: Vec<AuthSource>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationAttemptUpdatePayload {
    pub subscription_id: String,
    pub attempt: AuthAttempt,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode_ws_inbound, decode_ws_outbound};
    use serde_json::json;

    #[test]
    fn authentication_requests() {
        for message in [
            json!({"type":"authentication.list_sources.request","requestId":"r"}),
            json!({"type":"authentication.list_sources.request","requestId":"r","subscribe":true}),
            json!({"type":"authentication.start.request","requestId":"r","sourceId":"s","methodId":"m"}),
            json!({"type":"authentication.start.request","requestId":"r","sourceId":"s","methodId":"m","isLocalClient":false}),
            json!({"type":"authentication.observe_attempt.request","requestId":"r","attemptId":"a"}),
            json!({"type":"authentication.input.request","requestId":"r","attemptId":"a","promptId":"p","value":"v"}),
            json!({"type":"authentication.cancel.request","requestId":"r","attemptId":"a"}),
            json!({"type":"authentication.disconnect.request","requestId":"r","sourceId":"s"}),
            json!({"type":"authentication.revoke.request","requestId":"r","sourceId":"s"}),
        ] {
            let wire = json!({"type":"session","message":message});
            let decoded = decode_ws_inbound(&wire.to_string()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
        let long = json!({"type":"session","message":{
            "type":"authentication.input.request","requestId":"r","attemptId":"a","promptId":"p",
            "value":"x".repeat(16385),
        }});
        assert!(decode_ws_inbound(&long.to_string()).is_err());
    }

    #[test]
    fn authentication_responses_and_updates() {
        let source = |status| {
            json!({
                "id":"s","label":"Source","credentialType":"key.v1","supportsRevoke":true,
                "methods":[{"id":"m","label":"Method"}],"status":status,
            })
        };
        let sources = json!([
            source(
                json!({"status":"connected","accountLabel":"Ada","via":"env_override","envKey":"KEY","expiresAt":"2026-01-01T00:00:00Z"})
            ),
            source(json!({"status":"sign_in_required","reason":"missing"})),
            source(json!({"status":"error","message":"m"})),
            source(json!({"status":"unavailable","message":"m"})),
        ]);
        let attempt = json!({
            "id":"a","sourceId":"s","methodId":"m","state":"waiting","deadline":"2026-01-01T00:00:00Z",
            "step":{"message":"Sign in","actions":[
                {"type":"open_url","url":"HTTPS://example.org","label":"Open"},
                {"type":"show_code","code":"1234","instruction":"Compare"},
                {"type":"copy_command","command":"login","label":"Copy"},
            ],"expiresAt":"2026-01-01T00:00:00Z"},
            "prompt":{"id":"p","label":"Key","secret":true},
        });
        for message in [
            json!({"type":"authentication.list_sources.response","payload":{"requestId":"r","sources":sources,"subscriptionId":"i"}}),
            json!({"type":"authentication.start.response","payload":{"requestId":"r","attempt":attempt}}),
            json!({"type":"authentication.observe_attempt.response","payload":{"requestId":"r","attempt":attempt,"subscriptionId":"i"}}),
            json!({"type":"authentication.input.response","payload":{"requestId":"r","attempt":attempt}}),
            json!({"type":"authentication.cancel.response","payload":{"requestId":"r","attempt":attempt,"outcome":"too_late"}}),
            json!({"type":"authentication.disconnect.response","payload":{"requestId":"r"}}),
            json!({"type":"authentication.revoke.response","payload":{"requestId":"r"}}),
            json!({"type":"authentication.sources.update","payload":{"subscriptionId":"i","sources":sources}}),
            json!({"type":"authentication.attempt.update","payload":{"subscriptionId":"i","attempt":attempt}}),
        ] {
            let wire = json!({"type":"session","message":message});
            let decoded = decode_ws_outbound(&wire.to_string()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
    }

    #[test]
    fn invalid_steps_and_sources_are_refused() {
        let step = |actions: serde_json::Value| {
            serde_json::from_value::<AuthStep>(json!({"message":"m","actions":actions})).is_ok()
        };
        let link = |url| json!({"type":"open_url","url":url,"label":"Open"});
        assert!(step(json!([link("http://example.org")])));
        assert!(!step(json!([link("file:///etc/passwd")])));
        assert!(!step(
            json!([{"type":"copy_command","command":"","label":"Copy"}])
        ));
        assert!(!step(json!(vec![link("http://example.org"); 9])));
        let source = json!({"id":"s","label":"S","methods":[],"supportsRevoke":false});
        assert!(serde_json::from_value::<AuthSourceMetadata>(source).is_err());
    }
}
