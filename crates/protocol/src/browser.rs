//! Browser host registration and daemon-initiated browser automation RPCs.

use crate::{MaxUtf16String, NonEmptyString, UuidString};
use serde::{Deserialize, Deserializer, Serialize, de::Error};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserAutomationCommandName {
    ListTabs,
    NewTab,
    Snapshot,
    Click,
    Fill,
    Wait,
    Type,
    Keypress,
    Navigate,
    Back,
    Forward,
    Reload,
    Screenshot,
    Upload,
    Select,
    Hover,
    Drag,
    Logs,
    Evaluate,
    Scroll,
    Resize,
    CloseTab,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserHostRegisterRequestPayload {
    pub request_id: String,
    #[serde(deserialize_with = "nonempty")]
    pub host_kind: String,
    #[serde(
        default,
        deserialize_with = "label",
        skip_serializing_if = "Option::is_none"
    )]
    pub label: Option<String>,
    #[serde(
        default,
        deserialize_with = "instance_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub instance_id: Option<String>,
    #[serde(deserialize_with = "commands")]
    pub supported_commands: Vec<BrowserAutomationCommandName>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserHostRegisterResponsePayload {
    pub request_id: String,
    pub subscription_id: String,
}

/// The legacy hello capability tolerates commands from newer clients.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserHostCapability {
    #[serde(default = "default_host_kind", deserialize_with = "nonempty")]
    pub host_kind: String,
    #[serde(
        default,
        deserialize_with = "label",
        skip_serializing_if = "Option::is_none"
    )]
    pub label: Option<String>,
    #[serde(
        default,
        deserialize_with = "instance_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub instance_id: Option<String>,
    #[serde(deserialize_with = "legacy_commands")]
    pub supported_commands: Vec<BrowserAutomationCommandName>,
}

impl BrowserHostCapability {
    pub fn into_request(self, request_id: String) -> BrowserHostRegisterRequestPayload {
        BrowserHostRegisterRequestPayload {
            request_id,
            host_kind: self.host_kind,
            label: self.label,
            instance_id: self.instance_id,
            supported_commands: self.supported_commands,
        }
    }
}

fn default_host_kind() -> String {
    "browser host".to_owned()
}

fn nonempty<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    NonEmptyString::deserialize(d).map(String::from)
}

fn optional_nonempty<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    nonempty(d).map(Some)
}

fn label<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let value = MaxUtf16String::<160>::new(nonempty(d)?).map_err(D::Error::custom)?;
    Ok(Some(value.into_string()))
}

fn instance_id<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(Some(UuidString::deserialize(d)?.into_string()))
}

fn commands<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Vec<BrowserAutomationCommandName>, D::Error> {
    let commands = Vec::<BrowserAutomationCommandName>::deserialize(d)?;
    if commands.is_empty() {
        return Err(D::Error::custom("expected at least one browser command"));
    }
    Ok(commands)
}

fn legacy_commands<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Vec<BrowserAutomationCommandName>, D::Error> {
    let mut commands = Vec::new();
    for name in Vec::<NonEmptyString>::deserialize(d)? {
        if let Ok(command) = serde_json::from_value(Value::String(name.into_string()))
            && !commands.contains(&command)
        {
            commands.push(command);
        }
    }
    if commands.is_empty() {
        return Err(D::Error::custom(
            "expected at least one known browser command",
        ));
    }
    Ok(commands)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserAutomationCommand {
    pub command: BrowserAutomationCommandName,
    pub args: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrowserAutomationExecuteRequest {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    #[serde(deserialize_with = "nonempty")]
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "optional_nonempty",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "optional_nonempty",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    #[serde(
        default,
        deserialize_with = "optional_nonempty",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    pub command: BrowserAutomationCommand,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserAutomationErrorCode {
    BrowserDisabled,
    BrowserNoHost,
    BrowserTabNotFound,
    BrowserTabClosed,
    BrowserTimeout,
    ScreenshotNoFrame,
    BrowserDenied,
    BrowserUnsupported,
    BrowserStaleRef,
    BrowserUnknownError,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserAutomationError {
    pub code: BrowserAutomationErrorCode,
    #[serde(deserialize_with = "nonempty")]
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserDialogType {
    Alert,
    Confirm,
    Prompt,
    BeforeUnload,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserDialogAction {
    Accepted,
    Dismissed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserDialogEvent {
    #[serde(rename = "type")]
    pub kind: BrowserDialogType,
    pub message: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_value: Option<String>,
    pub action: BrowserDialogAction,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub prompt_text: Option<String>,
    pub timestamp: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAutomationExecuteResponsePayload {
    #[serde(deserialize_with = "nonempty")]
    pub request_id: String,
    #[serde(flatten, with = "outcome")]
    pub outcome: Result<Value, BrowserAutomationError>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub dialogs: Option<Vec<BrowserDialogEvent>>,
}

// Keep the boolean discriminator tied to the result variant in both directions.
mod outcome {
    use super::*;
    use serde::{Serializer, ser::SerializeMap};

    pub fn serialize<S: Serializer>(
        outcome: &Result<Value, BrowserAutomationError>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("ok", &outcome.is_ok())?;
        match outcome {
            Ok(result) => map.serialize_entry("result", result)?,
            Err(error) => map.serialize_entry("error", error)?,
        }
        map.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Result<Value, BrowserAutomationError>, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            ok: bool,
            result: Option<Value>,
            error: Option<BrowserAutomationError>,
        }
        let wire = Wire::deserialize(d)?;
        if wire.ok {
            let result = wire
                .result
                .ok_or_else(|| D::Error::missing_field("result"))?;
            BrowserAutomationCommandName::deserialize(&result["command"])
                .map_err(D::Error::custom)?;
            Ok(Ok(result))
        } else {
            Ok(Err(wire
                .error
                .ok_or_else(|| D::Error::missing_field("error"))?))
        }
    }
}
