//! Workspace terminal JSON messages (upstream `packages/protocol/src/messages.ts`,
//! "Terminal Messages" / "Terminal Outbound Messages", and `terminal-activity.ts`).
//!
//! The terminal byte stream itself travels in binary frames; see
//! [`crate::binary_frames::terminal`].

use crate::{
    HexColor, OptionalNullable, RequiredNullable, TerminalAttentionReason,
    json::deserialize_optional_nonnull as opt,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

// ---------------------------------------------------------------------------
// Number helpers
// ---------------------------------------------------------------------------

/// A JSON number that is an integer (JavaScript `5` and `5.0` are the same value).
fn js_integer<E: serde::de::Error>(number: &serde_json::Number) -> Result<i64, E> {
    if let Some(value) = number.as_i64() {
        return Ok(value);
    }
    if let Some(value) = number.as_u64() {
        return i64::try_from(value).map_err(|_| E::custom("integer out of range"));
    }
    let value = number
        .as_f64()
        .ok_or_else(|| E::custom("expected a number"))?;
    if value.fract() == 0.0 && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
        Ok(value as i64)
    } else {
        Err(E::custom("expected an integer"))
    }
}

fn deserialize_i64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    js_integer(&serde_json::Number::deserialize(deserializer)?)
}

fn deserialize_optional_i64<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<i64>, D::Error> {
    match Option::<serde_json::Number>::deserialize(deserializer)? {
        Some(number) => js_integer(&number).map(Some),
        None => Err(serde::de::Error::custom("expected a non-null value")),
    }
}

fn u32_from<E: serde::de::Error>(number: &serde_json::Number, positive: bool) -> Result<u32, E> {
    let value = js_integer::<E>(number)?;
    let value = u32::try_from(value).map_err(|_| E::custom("expected a nonnegative integer"))?;
    if positive && value == 0 {
        return Err(E::custom("expected a positive integer"));
    }
    Ok(value)
}

/// `z.number()` fields that carry cell coordinates or sizes. Upstream clients and
/// daemons only ever send nonnegative integers here.
fn deserialize_u32<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    u32_from(&serde_json::Number::deserialize(deserializer)?, false)
}

/// `z.number().int().positive()`.
fn deserialize_positive_u32<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    u32_from(&serde_json::Number::deserialize(deserializer)?, true)
}

fn deserialize_optional_u32<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u32>, D::Error> {
    match Option::<serde_json::Number>::deserialize(deserializer)? {
        Some(number) => u32_from(&number, false).map(Some),
        None => Err(serde::de::Error::custom("expected a non-null value")),
    }
}

fn deserialize_optional_nonnegative_u64<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    match Option::<serde_json::Number>::deserialize(deserializer)? {
        Some(number) => crate::json::nonnegative_js_safe_u64(&number)
            .map(Some)
            .ok_or_else(|| {
                serde::de::Error::custom("expected a nonnegative JavaScript-safe integer")
            }),
        None => Err(serde::de::Error::custom("expected a non-null value")),
    }
}

fn default_true() -> bool {
    true
}

// ---------------------------------------------------------------------------
// Shared value types
// ---------------------------------------------------------------------------

/// Upstream `TerminalDefaultColorsSchema`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalDefaultColors {
    pub foreground: HexColor,
    pub background: HexColor,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub cursor: Option<HexColor>,
}

/// `{ rows, cols }` with both `z.number().int().positive()`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalSize {
    #[serde(deserialize_with = "deserialize_positive_u32")]
    pub rows: u32,
    #[serde(deserialize_with = "deserialize_positive_u32")]
    pub cols: u32,
}

/// `z.enum(["claim", "update"])` on resize and palette messages.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum TerminalSizeIntent {
    Claim,
    Update,
}

/// `subscribe_terminal_request.restore.mode`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum TerminalRestoreMode {
    Live,
    VisibleSnapshot,
    FullSnapshot,
}

/// `subscribe_terminal_request.restore`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalRestoreOptions {
    pub mode: TerminalRestoreMode,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_nonnegative_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub scrollback_lines: Option<u64>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub size: Option<TerminalSize>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum TerminalMouseAction {
    Down,
    Up,
    Move,
}

/// Upstream `TerminalClientMessageSchema` (the `message` of `terminal_input`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum TerminalClientMessage {
    Input {
        data: String,
    },
    Resize {
        #[serde(deserialize_with = "deserialize_u32")]
        rows: u32,
        #[serde(deserialize_with = "deserialize_u32")]
        cols: u32,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        intent: Option<TerminalSizeIntent>,
    },
    Mouse {
        #[serde(deserialize_with = "deserialize_u32")]
        row: u32,
        #[serde(deserialize_with = "deserialize_u32")]
        col: u32,
        #[serde(deserialize_with = "deserialize_u32")]
        button: u32,
        action: TerminalMouseAction,
    },
    Palette {
        default_colors: TerminalDefaultColors,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        intent: Option<TerminalSizeIntent>,
    },
}

/// Upstream `TERMINAL_ACTIVITY_STATES`. Unknown or missing states decode as
/// `Idle` (upstream `.catch("idle")`).
#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum TerminalActivityState {
    #[default]
    Idle,
    Working,
    Attention,
}

impl<'de> Deserialize<'de> for TerminalActivityState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match Value::deserialize(deserializer)?.as_str() {
            Some("working") => Self::Working,
            Some("attention") => Self::Attention,
            _ => Self::Idle,
        })
    }
}

/// `attentionReason: z.enum([...]).nullable().optional().catch(null)`: a present
/// but invalid value decodes as null.
fn deserialize_attention_reason<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<OptionalNullable<TerminalAttentionReason>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    Ok(TerminalAttentionReason::deserialize(&value)
        .map(OptionalNullable::Value)
        .unwrap_or(OptionalNullable::Null))
}

/// Upstream `TerminalActivitySchema`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalActivity {
    #[serde(default)]
    pub state: TerminalActivityState,
    #[serde(
        default,
        deserialize_with = "deserialize_attention_reason",
        skip_serializing_if = "OptionalNullable::is_missing"
    )]
    pub attention_reason: OptionalNullable<TerminalAttentionReason>,
    /// Milliseconds since the Unix epoch (`Date.now()`).
    #[serde(deserialize_with = "deserialize_i64")]
    pub changed_at: i64,
}

/// Upstream `TerminalInfoSchema` (`create_terminal_response.terminal`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalInfo {
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub created_at: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_script: Option<bool>,
    pub id: String,
    pub name: String,
    pub cwd: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub activity: OptionalNullable<TerminalActivity>,
}

/// Upstream `TerminalInfoSchema.partial({ cwd: true })` used by
/// `list_terminals_response` and `terminals_changed`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalListItem {
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub created_at: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_script: Option<bool>,
    pub id: String,
    pub name: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub activity: OptionalNullable<TerminalActivity>,
}

impl From<TerminalInfo> for TerminalListItem {
    fn from(info: TerminalInfo) -> Self {
        Self {
            created_at: info.created_at,
            is_script: info.is_script,
            id: info.id,
            name: info.name,
            cwd: Some(info.cwd),
            workspace_id: info.workspace_id,
            title: info.title,
            activity: info.activity,
        }
    }
}

/// Upstream `TerminalCellSchema`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalCell {
    pub char: String,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_u32",
        skip_serializing_if = "Option::is_none"
    )]
    pub fg: Option<u32>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_u32",
        skip_serializing_if = "Option::is_none"
    )]
    pub bg: Option<u32>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_u32",
        skip_serializing_if = "Option::is_none"
    )]
    pub fg_mode: Option<u32>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_u32",
        skip_serializing_if = "Option::is_none"
    )]
    pub bg_mode: Option<u32>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub bold: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub italic: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub underline: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub dim: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub inverse: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub strikethrough: Option<bool>,
}

/// Upstream `TerminalCursorStyleSchema`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum TerminalCursorStyle {
    Block,
    Underline,
    Bar,
}

/// Upstream `TerminalCursorSchema`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalCursor {
    #[serde(deserialize_with = "deserialize_u32")]
    pub row: u32,
    #[serde(deserialize_with = "deserialize_u32")]
    pub col: u32,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub hidden: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub style: Option<TerminalCursorStyle>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub blink: Option<bool>,
}

/// Upstream `TerminalStateSchema`, the JSON payload of a `Snapshot` binary frame.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalState {
    #[serde(deserialize_with = "deserialize_u32")]
    pub rows: u32,
    #[serde(deserialize_with = "deserialize_u32")]
    pub cols: u32,
    pub grid: Vec<Vec<TerminalCell>>,
    pub scrollback: Vec<Vec<TerminalCell>>,
    pub cursor: TerminalCursor,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    /// Soft-wrap flags aligned with `grid`; sent only to clients advertising
    /// `terminalReflowableSnapshot`.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub grid_wrapped: Option<Vec<bool>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub scrollback_wrapped: Option<Vec<bool>>,
}

// ---------------------------------------------------------------------------
// Inbound (client -> daemon)
// ---------------------------------------------------------------------------

/// `list_terminals_request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ListTerminalsRequestPayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    pub request_id: String,
}

/// `subscribe_terminals_request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeTerminalsRequestPayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub request_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
}

/// `unsubscribe_terminals_request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UnsubscribeTerminalsRequestPayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
}

/// `create_terminal_request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CreateTerminalRequestPayload {
    pub cwd: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub command: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub args: Option<Vec<String>>,
    /// Initial active palette so OSC 10/11/12 queries match the client theme.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_colors: Option<TerminalDefaultColors>,
    /// Initial PTY size; daemons default to 80x24 when omitted.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub size: Option<TerminalSize>,
    pub request_id: String,
}

/// `terminal.rename.request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RenameTerminalRequestPayload {
    pub terminal_id: String,
    pub title: String,
    pub request_id: String,
}

/// `subscribe_terminal_request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeTerminalRequestPayload {
    pub terminal_id: String,
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub restore: Option<TerminalRestoreOptions>,
}

/// `unsubscribe_terminal_request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UnsubscribeTerminalRequestPayload {
    pub terminal_id: String,
}

/// `terminal_input`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalInputPayload {
    pub terminal_id: String,
    pub message: TerminalClientMessage,
}

/// `kill_terminal_request`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct KillTerminalRequestPayload {
    pub terminal_id: String,
    pub request_id: String,
}

/// `capture_terminal_request`. `stripAnsi` defaults to `true`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CaptureTerminalRequestPayload {
    pub terminal_id: String,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_i64",
        skip_serializing_if = "Option::is_none"
    )]
    pub start: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_i64",
        skip_serializing_if = "Option::is_none"
    )]
    pub end: Option<i64>,
    #[serde(default = "default_true")]
    pub strip_ansi: bool,
    pub request_id: String,
}

// ---------------------------------------------------------------------------
// Outbound (daemon -> client)
// ---------------------------------------------------------------------------

/// `list_terminals_response`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ListTerminalsResponsePayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    pub terminals: Vec<TerminalListItem>,
    pub request_id: String,
}

/// `terminals_changed`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalsChangedPayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub request_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    pub terminals: Vec<TerminalListItem>,
}

/// `create_terminal_response`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CreateTerminalResponsePayload {
    pub terminal: RequiredNullable<TerminalInfo>,
    pub error: RequiredNullable<String>,
    pub request_id: String,
}

/// `terminal.rename.response`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RenameTerminalResponsePayload {
    pub request_id: String,
    pub success: bool,
    pub error: RequiredNullable<String>,
}

/// The literal JSON `null` (`z.null()`): required, and only `null` decodes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct JsonNull;

impl Serialize for JsonNull {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_unit()
    }
}

impl<'de> Deserialize<'de> for JsonNull {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        <()>::deserialize(deserializer).map(|()| Self)
    }
}

/// Successful `subscribe_terminal_response`: binary frames for this terminal
/// use `slot` until it is unsubscribed.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeTerminalSuccessPayload {
    pub terminal_id: String,
    pub slot: u8,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub error: JsonNull,
    pub request_id: String,
}

/// Failed `subscribe_terminal_response`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeTerminalFailurePayload {
    pub terminal_id: String,
    pub error: String,
    pub request_id: String,
}

/// `subscribe_terminal_response` payload union (success first, as upstream).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum SubscribeTerminalResponsePayload {
    Success(SubscribeTerminalSuccessPayload),
    Failure(SubscribeTerminalFailurePayload),
}

impl SubscribeTerminalResponsePayload {
    pub fn request_id(&self) -> &str {
        match self {
            Self::Success(payload) => &payload.request_id,
            Self::Failure(payload) => &payload.request_id,
        }
    }

    pub fn terminal_id(&self) -> &str {
        match self {
            Self::Success(payload) => &payload.terminal_id,
            Self::Failure(payload) => &payload.terminal_id,
        }
    }
}

/// `kill_terminal_response`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct KillTerminalResponsePayload {
    pub terminal_id: String,
    pub success: bool,
    pub request_id: String,
}

/// `capture_terminal_response`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CaptureTerminalResponsePayload {
    pub terminal_id: String,
    pub lines: Vec<String>,
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub total_lines: u64,
    pub request_id: String,
}

/// `terminal_stream_exit`. `error` reports an observation failure; the
/// terminal process may still be running.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalStreamExitPayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub terminal_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<String>,
}
