//! Who may connect: accounts, their devices, invitations and the access policy.
use serde::{Deserialize, Deserializer, Serialize, de::Error};

use crate::{DaemonPermission, EntityMetadata, OptionalNullable, RequiredNullable};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccessMode {
    /// Everyone who reaches the daemon is its owner.
    Open,
    Protected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessInvitationTargetKind {
    ExistingAccount,
    NewAccount,
}

/// The only signature devices prove themselves with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKeyAlgorithm {
    Ed25519,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessPolicy {
    pub mode: AccessMode,
    pub relay_requires_auth: bool,
    pub updated_at: String,
}

/// What a role stands for (upstream `ACCESS_PERMISSION_PRESETS`).
pub fn role_permissions(owner: bool) -> Vec<DaemonPermission> {
    let mut permissions = DaemonPermission::ALL.to_vec();
    if !owner {
        permissions.retain(|permission| {
            !matches!(
                permission,
                DaemonPermission::DaemonManage
                    | DaemonPermission::AccessManage
                    | DaemonPermission::TunnelManage
            )
        });
    }
    permissions
}

/// A device that may sign in as an account.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessCredentialSummary {
    pub id: String,
    pub account_id: String,
    pub alg: DeviceKeyAlgorithm,
    pub public_key_b64: String,
    pub label: String,
    pub client_type: String,
    pub created_at: String,
    pub last_used_at: String,
    pub revoked_at: RequiredNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessAccountEntry {
    pub id: String,
    /// Software rather than a person.
    pub service: bool,
    pub label: String,
    pub avatar_revision: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub permissions: Option<Vec<DaemonPermission>>,
    /// Only an account manager receives it.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata: Option<EntityMetadata>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub created_at: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub credentials: Option<Vec<AccessCredentialSummary>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessCurrentAccount {
    pub id: String,
    pub service: bool,
    pub label: String,
    pub avatar_revision: RequiredNullable<String>,
    pub permissions: Vec<DaemonPermission>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessInvitationSummary {
    pub id: String,
    pub target_kind: AccessInvitationTargetKind,
    pub target_account_id: RequiredNullable<String>,
    pub target_label: RequiredNullable<String>,
    pub target_permissions: RequiredNullable<Vec<DaemonPermission>>,
    pub expires_at: String,
    pub created_by_account_id: String,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessStatusGetRequest {
    pub request_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessStatusGetResponsePayload {
    pub request_id: String,
    pub policy: AccessPolicy,
    pub current_account: AccessCurrentAccount,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessPolicySetRequest {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub mode: Option<AccessMode>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub relay_requires_auth: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessPolicySetResponsePayload {
    pub request_id: String,
    pub policy: AccessPolicy,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub enrolled_credential_id: OptionalNullable<String>,
    pub disconnected_session_count: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessAccountsListRequest {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub observe: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessAccountsListResponsePayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub accounts: Vec<AccessAccountEntry>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub invitations: Option<Vec<AccessInvitationSummary>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum AccessAvatarSource {
    /// The initial of the account.
    Default,
    Upload {
        /// At most 512 KiB as base64.
        data: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessAvatarPayload {
    pub data: String,
    pub mime_type: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessAccountAvatarSetRequest {
    pub request_id: String,
    /// The account that asks when missing.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub account_id: Option<String>,
    pub source: AccessAvatarSource,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessAccountAvatarSetResponsePayload {
    pub request_id: String,
    pub account_id: String,
    pub avatar_revision: RequiredNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessAccountAvatarGetRequest {
    pub request_id: String,
    pub account_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessAccountAvatarGetResponsePayload {
    pub request_id: String,
    pub account_id: String,
    pub avatar_revision: RequiredNullable<String>,
    pub avatar: RequiredNullable<AccessAvatarPayload>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessAccountsChangedPayload {
    pub subscription_id: String,
    pub accounts: Vec<AccessAccountEntry>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub invitations: Option<Vec<AccessInvitationSummary>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessAccountUpdateRequest {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub account_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub label: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub permissions: Option<Vec<DaemonPermission>>,
    /// Replaces top-level keys. `null` removes one.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata: Option<EntityMetadata>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessAccountUpdateResponsePayload {
    pub request_id: String,
    pub account: AccessAccountEntry,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessAccountRevokeRequest {
    pub request_id: String,
    pub account_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessAccountRevokeResponsePayload {
    pub request_id: String,
    pub account_id: String,
    pub revoked: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessAccountUpsertExternalRequest {
    pub request_id: String,
    pub provider: String,
    pub subject: String,
    pub label: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub service: Option<bool>,
    pub permissions: Vec<DaemonPermission>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata: Option<EntityMetadata>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub allow_reactivate: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessAccountUpsertExternalResponsePayload {
    pub request_id: String,
    pub account: AccessAccountEntry,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessCredentialRevokeRequest {
    pub request_id: String,
    pub credential_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessCredentialRevokeResponsePayload {
    pub request_id: String,
    pub credential_id: String,
    pub revoked: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessInvitationCreateRequest {
    pub request_id: String,
    pub target_kind: AccessInvitationTargetKind,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub target_account_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub target_label: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub target_permissions: Option<Vec<DaemonPermission>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_in_ms: Option<u64>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessInvitationCreateResponsePayload {
    pub request_id: String,
    pub invitation: AccessInvitationSummary,
    /// Shown once. The daemon keeps only its hash.
    pub token: String,
}

impl std::fmt::Debug for AccessInvitationCreateResponsePayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccessInvitationCreateResponsePayload")
            .field("request_id", &self.request_id)
            .field("invitation", &self.invitation)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessInvitationListRequest {
    pub request_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessInvitationListResponsePayload {
    pub request_id: String,
    pub invitations: Vec<AccessInvitationSummary>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessInvitationRevokeRequest {
    pub request_id: String,
    pub invitation_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessInvitationRevokeResponsePayload {
    pub request_id: String,
    pub invitation_id: String,
    pub revoked: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessSessionEvictRequest {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub session_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub account_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessSessionEvictResponsePayload {
    pub request_id: String,
    pub evicted: u64,
}

fn nonempty_strings<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    let values = Vec::<String>::deserialize(deserializer)?;
    if values.iter().any(String::is_empty) {
        return Err(D::Error::custom("expected non-empty strings"));
    }
    Ok(Some(values))
}

/// The part of a daemon a session reaches. A list that is missing does not limit it, an empty
/// one matches nothing, and every list that is there must match.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionScope {
    #[serde(
        default,
        deserialize_with = "nonempty_strings",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_ids: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "nonempty_strings",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_ids: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "nonempty_strings",
        skip_serializing_if = "Option::is_none"
    )]
    pub path_prefixes: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessSessionSetScopeRequest {
    pub request_id: String,
    pub session_id: String,
    /// Null lifts the limit.
    pub scope: RequiredNullable<SessionScope>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessSessionSetScopeResponsePayload {
    pub request_id: String,
    pub session_id: String,
    pub updated: bool,
    pub scope: RequiredNullable<SessionScope>,
}

/// The bytes a device signs to answer `hello.challenge`.
pub fn device_auth_transcript(
    server_id: &str,
    daemon_public_key_b64: &str,
    nonce: &str,
) -> Vec<u8> {
    format!("paseo-device-auth/1\0{server_id}\0{daemon_public_key_b64}\0{nonce}").into_bytes()
}
