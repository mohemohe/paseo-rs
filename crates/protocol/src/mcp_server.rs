//! MCP Server: Paseo's tools over HTTP for clients outside Paseo (upstream `mcp-server.ts`).
use serde::{Deserialize, Deserializer, Serialize, de::Error};

use crate::json::deserialize_optional_nonnull as opt;
use crate::{DaemonPermission, OptionalNullable, RequiredNullable, TunnelStability, TunnelState};

const MAX_PERMISSIONS: usize = 32;

fn bounded<'de, D: Deserializer<'de>>(d: D, min: usize, max: usize) -> Result<String, D::Error> {
    let value = String::deserialize(d)?;
    if !(min..=max).contains(&value.encode_utf16().count()) {
        return Err(D::Error::custom(format!(
            "expected {min} to {max} characters"
        )));
    }
    Ok(value)
}

fn identifier<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    bounded(d, 1, 256)
}

fn label<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let value = String::deserialize(d)?.trim().to_owned();
    if !(1..=100).contains(&value.encode_utf16().count()) {
        return Err(D::Error::custom("expected a name of 1 to 100 characters"));
    }
    Ok(value)
}

fn optional_text<'de, D: Deserializer<'de>>(
    d: D,
    max: usize,
) -> Result<OptionalNullable<String>, D::Error> {
    let value = OptionalNullable::<String>::deserialize(d)?;
    if let OptionalNullable::Value(text) = &value
        && !(1..=max).contains(&text.encode_utf16().count())
    {
        return Err(D::Error::custom(format!("expected 1 to {max} characters")));
    }
    Ok(value)
}

fn provider_id<'de, D: Deserializer<'de>>(d: D) -> Result<OptionalNullable<String>, D::Error> {
    optional_text(d, 256)
}

fn public_url<'de, D: Deserializer<'de>>(d: D) -> Result<OptionalNullable<String>, D::Error> {
    optional_text(d, 2048)
}

fn granted<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<DaemonPermission>, D::Error> {
    let value = Vec::deserialize(d)?;
    if !(1..=MAX_PERMISSIONS).contains(&value.len()) {
        return Err(D::Error::custom("expected 1 to 32 permissions"));
    }
    Ok(value)
}

fn optional_granted<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<DaemonPermission>>, D::Error> {
    granted(d).map(Some)
}

fn optional_defaults<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<DaemonPermission>>, D::Error> {
    let value = Vec::deserialize(d)?;
    if value.len() > MAX_PERMISSIONS {
        return Err(D::Error::custom("expected at most 32 permissions"));
    }
    Ok(Some(value))
}

/// An optional tunnel that adds a public URL for the MCP Server.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerTunnelStatus {
    pub provider_id: String,
    pub state: TunnelState,
    pub url: RequiredNullable<String>,
    /// `Ephemeral` URLs change when the tunnel restarts, which breaks saved app connections.
    pub stability: RequiredNullable<TunnelStability>,
    pub detail: RequiredNullable<String>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerAuthSettings {
    /// Static tokens the owner created in Paseo work.
    pub bearer_tokens: bool,
    /// Apps can sign in over OAuth 2.1. Missing from daemons without `mcpServerOAuth`.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub oauth: Option<bool>,
    /// Granted to every request while both `bearer_tokens` and `oauth` are off.
    pub default_permissions: Vec<DaemonPermission>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerStatus {
    pub enabled: bool,
    pub tunnel: RequiredNullable<McpServerTunnelStatus>,
    /// The owner's own URL for a reverse proxy or domain in front of the daemon.
    pub public_url: RequiredNullable<String>,
    /// Every MCP URL that works now, most public first.
    pub mcp_urls: Vec<String>,
    pub auth: McpServerAuthSettings,
}

/// `Token`: created by the owner in Paseo. `Oauth`: issued to an app the owner approved.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum McpServerAuthKind {
    Token,
    Oauth,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerCredential {
    pub id: String,
    pub label: String,
    /// Missing from daemons without `mcpServerOAuth`, which only have tokens.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub auth_kind: Option<McpServerAuthKind>,
    /// Where a signed-in app's browser returned after approval. Null for tokens.
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub redirect_host: OptionalNullable<String>,
    pub permissions: Vec<DaemonPermission>,
    pub created_at: String,
    pub last_used_at: RequiredNullable<String>,
    pub expires_at: RequiredNullable<String>,
}

/// An app's sign-in waiting for the owner to approve or deny it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerApproval {
    pub id: String,
    pub client_name: String,
    /// Where the app's browser returns once the owner decides.
    pub redirect_host: String,
    /// Shown on both the sign-in page and in Paseo, so the owner approves the right browser.
    pub verification_code: String,
    pub created_at: String,
    pub expires_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerAccess {
    pub credentials: Vec<McpServerCredential>,
    /// Missing from daemons without `mcpServerOAuth`.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub approvals: Option<Vec<McpServerApproval>>,
}

/// Asks for the status or the access list, and with `observe` for its changes.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerObserveRequestPayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub observe: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerGetStatusResponsePayload {
    pub request_id: String,
    pub status: McpServerStatus,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerStatusChangedPayload {
    pub subscription_id: String,
    pub status: McpServerStatus,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerAuthPatch {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub bearer_tokens: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub oauth: Option<bool>,
    #[serde(
        default,
        deserialize_with = "optional_defaults",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_permissions: Option<Vec<DaemonPermission>>,
}

/// Changes only the fields it carries. `null` clears the tunnel or public URL.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfigPatch {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "provider_id",
        skip_serializing_if = "OptionalNullable::is_missing"
    )]
    pub tunnel_provider_id: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "public_url",
        skip_serializing_if = "OptionalNullable::is_missing"
    )]
    pub public_url: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub auth: Option<McpServerAuthPatch>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfigureRequestPayload {
    pub request_id: String,
    #[serde(flatten)]
    pub patch: McpServerConfigPatch,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfigureResponsePayload {
    pub request_id: String,
    pub status: McpServerStatus,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerAccessListResponsePayload {
    pub request_id: String,
    #[serde(flatten)]
    pub access: McpServerAccess,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerAccessChangedPayload {
    pub subscription_id: String,
    #[serde(flatten)]
    pub access: McpServerAccess,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerTokensCreateRequestPayload {
    pub request_id: String,
    #[serde(deserialize_with = "label")]
    pub label: String,
    #[serde(deserialize_with = "granted")]
    pub permissions: Vec<DaemonPermission>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerTokensCreateResponsePayload {
    pub request_id: String,
    pub credential: McpServerCredential,
    /// Shown once. The daemon keeps only its hash.
    pub token: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerCredentialsRevokeRequestPayload {
    pub request_id: String,
    #[serde(deserialize_with = "identifier")]
    pub credential_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerCredentialsRevokeResponsePayload {
    pub request_id: String,
    pub credential_id: String,
    pub revoked: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum McpServerDecision {
    Approve,
    Deny,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerApprovalsDecideRequestPayload {
    pub request_id: String,
    #[serde(deserialize_with = "identifier")]
    pub approval_id: String,
    pub decision: McpServerDecision,
    /// Required to approve.
    #[serde(
        default,
        deserialize_with = "optional_granted",
        skip_serializing_if = "Option::is_none"
    )]
    pub permissions: Option<Vec<DaemonPermission>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerApprovalsDecideResponsePayload {
    pub request_id: String,
    pub approval_id: String,
}

/// Asks for a one-time code the owner types into an app's sign-in page.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerApprovalCodesCreateRequestPayload {
    pub request_id: String,
    #[serde(deserialize_with = "granted")]
    pub permissions: Vec<DaemonPermission>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerApprovalCodesCreateResponsePayload {
    pub request_id: String,
    pub code: String,
    pub expires_at: String,
}

/// What the owner picks from. A preset expands into permissions before it reaches the daemon, so
/// one that grows never widens old grants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpServerPreset {
    Read,
    Orchestrate,
    Full,
}

impl McpServerPreset {
    pub const ALL: [Self; 3] = [Self::Read, Self::Orchestrate, Self::Full];

    pub const fn permissions(self) -> &'static [DaemonPermission] {
        use DaemonPermission as P;
        match self {
            Self::Read => &[P::DaemonRead, P::WorkspaceRead],
            Self::Orchestrate => &[P::DaemonRead, P::WorkspaceRead, P::WorkspaceWrite],
            Self::Full => &[
                P::DaemonRead,
                P::WorkspaceRead,
                P::WorkspaceWrite,
                P::WorkspaceManage,
                P::AutomationManage,
            ],
        }
    }

    /// The preset that grants exactly `permissions`.
    pub fn matching(permissions: &[DaemonPermission]) -> Option<Self> {
        Self::ALL.into_iter().find(|preset| {
            let expected = preset.permissions();
            expected.iter().all(|item| permissions.contains(item))
                && permissions.iter().all(|item| expected.contains(item))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode_ws_inbound, decode_ws_outbound};
    use serde_json::json;

    #[test]
    fn requests() {
        for message in [
            json!({"type":"mcp_server.get_status.request","requestId":"r","observe":true}),
            json!({"type":"mcp_server.configure.request","requestId":"r","enabled":true,"tunnelProviderId":null,
                "publicUrl":"https://mcp.example.com","auth":{"oauth":true,"defaultPermissions":[]}}),
            json!({"type":"mcp_server.access.list.request","requestId":"r"}),
            json!({"type":"mcp_server.tokens.create.request","requestId":"r","label":"CI","permissions":["daemon.read"],"expiresAt":"2030-01-01T00:00:00Z"}),
            json!({"type":"mcp_server.credentials.revoke.request","requestId":"r","credentialId":"c"}),
            json!({"type":"mcp_server.approvals.decide.request","requestId":"r","approvalId":"a","decision":"approve","permissions":["workspace.read"]}),
            json!({"type":"mcp_server.approvals.decide.request","requestId":"r","approvalId":"a","decision":"deny"}),
            json!({"type":"mcp_server.approval_codes.create.request","requestId":"r","permissions":["workspace.read"]}),
        ] {
            let wire = json!({"type":"session","message":message});
            let decoded = decode_ws_inbound(&wire.to_string()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
        for (key, value) in [
            ("label", json!("  ")),
            ("permissions", json!([])),
            ("permissions", json!(["root"])),
        ] {
            let mut wire = json!({"requestId":"r","label":"CI","permissions":["daemon.read"]});
            wire[key] = value;
            assert!(serde_json::from_value::<McpServerTokensCreateRequestPayload>(wire).is_err());
        }
    }

    #[test]
    fn responses_and_events() {
        let status = json!({"enabled":true,
            "tunnel":{"providerId":"p","state":"ready","url":"https://t.example","stability":"stable","detail":null,"error":null},
            "publicUrl":null,"mcpUrls":["https://t.example/mcp"],
            "auth":{"bearerTokens":true,"oauth":false,"defaultPermissions":[]}});
        let credential = json!({"id":"c","label":"CI","authKind":"oauth","redirectHost":"app.example",
            "permissions":["daemon.read"],"createdAt":"t","lastUsedAt":null,"expiresAt":null});
        let approval = json!({"id":"a","clientName":"App","redirectHost":"app.example",
            "verificationCode":"123-456","createdAt":"t","expiresAt":"u"});
        for message in [
            json!({"type":"mcp_server.get_status.response","payload":{"requestId":"r","status":status,"subscriptionId":"s"}}),
            json!({"type":"mcp_server.status.changed","payload":{"subscriptionId":"s","status":status}}),
            json!({"type":"mcp_server.configure.response","payload":{"requestId":"r","status":status}}),
            json!({"type":"mcp_server.access.list.response","payload":{"requestId":"r","credentials":[credential],"approvals":[approval]}}),
            json!({"type":"mcp_server.access.changed","payload":{"subscriptionId":"s","credentials":[],"approvals":[]}}),
            json!({"type":"mcp_server.tokens.create.response","payload":{"requestId":"r","credential":credential,"token":"pmcp_x"}}),
            json!({"type":"mcp_server.credentials.revoke.response","payload":{"requestId":"r","credentialId":"c","revoked":true}}),
            json!({"type":"mcp_server.approvals.decide.response","payload":{"requestId":"r","approvalId":"a"}}),
            json!({"type":"mcp_server.approval_codes.create.response","payload":{"requestId":"r","code":"AAAAA-BBBBB","expiresAt":"t"}}),
        ] {
            let wire = json!({"type":"session","message":message});
            let decoded = decode_ws_outbound(&wire.to_string()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
    }

    #[test]
    fn a_preset_matches_whatever_the_order() {
        use DaemonPermission as P;
        assert_eq!(
            McpServerPreset::matching(&[P::WorkspaceRead, P::DaemonRead]),
            Some(McpServerPreset::Read)
        );
        assert_eq!(McpServerPreset::matching(&[P::DaemonRead]), None);
    }
}
