//! Plugin RPC/lifecycle wire types. Binary plugin host frames are intentionally not represented.

use crate::validated::{IsoDateTimeString, PluginId};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

fn deserialize_nonnegative_js_safe_u64<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<u64, D::Error> {
    let number = serde_json::Number::deserialize(deserializer)?;
    crate::json::nonnegative_js_safe_u64(&number)
        .ok_or_else(|| serde::de::Error::custom("expected a nonnegative JavaScript-safe integer"))
}

fn serialize_nonnegative_js_safe_u64<S: Serializer>(
    value: &u64,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if *value <= crate::json::MAX_JS_SAFE_INTEGER_U64 {
        serializer.serialize_u64(*value)
    } else {
        Err(<S::Error as serde::ser::Error>::custom(
            "expected a nonnegative JavaScript-safe integer",
        ))
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PluginStatus {
    Running,
    Disabled,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginRegistryIdentity {
    pub url: String,
    pub id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum PluginSourceIdentity {
    #[serde(rename = "directory")]
    Directory { path: String },
    #[serde(rename = "git")]
    Git {
        remote: String,
        plugin_path: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        registry: Option<PluginRegistryIdentity>,
    },
    #[serde(rename = "npm")]
    Npm {
        package_name: String,
        plugin_path: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        registry: Option<PluginRegistryIdentity>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginInstallation {
    pub identity: PluginSourceIdentity,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub current_revision: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginNpmInstallation {
    pub package_name: String,
    pub requested_spec: String,
    pub version: String,
    pub integrity: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PluginSourceKind {
    Directory,
    Git,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginListItem {
    pub id: PluginId,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub media: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    pub path: String,
    pub enabled: bool,
    pub status: PluginStatus,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub source: Option<PluginSourceKind>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub npm: Option<PluginNpmInstallation>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub installation: Option<PluginInstallation>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub remote: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub r#ref: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub commit: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PluginLogStream {
    Stdout,
    Stderr,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginLogEntry {
    #[serde(
        deserialize_with = "deserialize_nonnegative_js_safe_u64",
        serialize_with = "serialize_nonnegative_js_safe_u64"
    )]
    pub sequence: u64,
    pub timestamp: IsoDateTimeString,
    pub stream: PluginLogStream,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginRequirements {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub paseo: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub app: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginCatalogCachedClientBundle {
    pub id: PluginId,
    pub client_bundle_hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginCatalogGetRequestPayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub cached_client_bundles: Option<Vec<PluginCatalogCachedClientBundle>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginCatalogEntry {
    pub id: PluginId,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub client_bundle: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub client_bundle_hash: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub requirements: Option<PluginRequirements>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginCatalogGetResponsePayload {
    pub request_id: String,
    pub plugins: Vec<PluginCatalogEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginListRequestPayload {
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginListResponsePayload {
    pub request_id: String,
    pub plugins: Vec<PluginListItem>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginLogsGetRequestPayload {
    pub request_id: String,
    pub plugin_id: PluginId,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginLogsGetResponsePayload {
    pub request_id: String,
    pub plugin_id: PluginId,
    pub entries: Vec<PluginLogEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginDirectoryInstallRequestPayload {
    pub request_id: String,
    pub path: crate::validated::NonEmptyString,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<PluginId>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginDirectoryInspectRequestPayload {
    pub request_id: String,
    pub path: crate::validated::NonEmptyString,
}

/// Upstream accepts `source` as an opaque non-empty string and parses it later
/// as a directory, Git, npm, GitHub, or registry reference; there is no wire
/// union for these variants. The MVP daemon services only directory references.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginSourceInstallRequestPayload {
    pub request_id: String,
    pub source: crate::validated::NonEmptyString,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<PluginId>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub r#ref: Option<crate::validated::NonEmptyString>,
    /// COMPAT(plugin-source-path): accepted for v0.7 clients; upstream removal
    /// is scheduled after 2027-09-01.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub plugin_path: Option<crate::validated::NonEmptyString>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginDirectoryInspectResponsePayload {
    pub request_id: String,
    pub id: PluginId,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginRpcInvokeRequestPayload {
    pub request_id: String,
    pub plugin_id: PluginId,
    pub method: crate::validated::NonEmptyString,
    #[serde(
        default,
        skip_serializing_if = "crate::json::OptionalNullable::is_missing"
    )]
    pub input: crate::json::OptionalNullable<Value>,
}

/// Upstream requires the subscribe `input` key to be present even though its
/// JSON value is arbitrary and may be null. Invoke input/output remain optional.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginRpcSubscribeRequestPayload {
    pub request_id: String,
    pub plugin_id: PluginId,
    pub method: crate::validated::NonEmptyString,
    pub input: crate::json::OptionalNullable<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginIdRequestPayload {
    pub request_id: String,
    pub plugin_id: PluginId,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginRpcInvokeResponsePayload {
    pub request_id: String,
    #[serde(
        default,
        skip_serializing_if = "crate::json::OptionalNullable::is_missing"
    )]
    pub output: crate::json::OptionalNullable<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginRpcSubscribeResponsePayload {
    pub request_id: String,
    pub subscription_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginRpcEventPayload {
    pub subscription_id: String,
    pub event: crate::json::OptionalNullable<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginRpcClosedPayload {
    pub subscription_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginMutationResponsePayload {
    pub request_id: String,
    pub plugin: PluginListItem,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginRemoveResponsePayload {
    pub request_id: String,
}
