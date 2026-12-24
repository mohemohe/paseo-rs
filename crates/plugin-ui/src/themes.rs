//! `client.addTheme`: a palette for the whole app.
use boa_engine::object::JsObject;
use boa_engine::property::PropertyKey;
use boa_engine::{Context, JsResult, JsString, JsValue, js_string};
use serde::{Deserialize, Serialize};

use crate::host::{
    HostStateHandle, Registration, RegistrationKind, emit_console, ensure_unique_contribution,
    plugin_text, registration_remover, type_error, warn_skipped,
};
use crate::types::ConsoleStream;

const FIELDS: [&str; 4] = ["id", "name", "appearance", "colors"];
const COLORS: [&str; 14] = [
    "background",
    "foreground",
    "raised",
    "control",
    "border",
    "accent",
    "mutedForeground",
    "ring",
    "sidebar",
    "sidebarHover",
    "sidebarSelected",
    "surface3",
    "surface4",
    "foregroundExtraMuted",
];
/// A name that is not a translation.
const NAME_MAX_LENGTH: usize = 60;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PluginThemeAppearance {
    Light,
    Dark,
}

/// The colors a theme picks, as `#rgb`, `#rrggbb` or `#rrggbbaa`; the app derives the others.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginThemeColors {
    pub background: String,
    pub foreground: String,
    pub raised: String,
    pub control: String,
    pub border: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent: Option<String>,
    pub muted_foreground: String,
    pub ring: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_hover: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_selected: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface4: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_extra_muted: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginThemeContribution {
    pub id: String,
    /// In the app's language.
    pub name: String,
    pub appearance: PluginThemeAppearance,
    pub colors: PluginThemeColors,
}

pub(crate) fn add_theme(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("addTheme expects a registration object"))?;
    let kind = RegistrationKind::Theme;
    let id = kind.id(&source, context)?;
    let state = HostStateHandle::get(context)?;
    ensure_unique_contribution(&state.0.borrow(), kind, &id)?;
    let theme = match read(&id, &source, context)? {
        Ok(theme) => theme,
        Err(reason) => {
            warn_skipped(&format!("unsupported theme {id}: {reason}"), context)?;
            return Ok(crate::shortcuts::nothing_registered(context));
        }
    };
    let registration_id = {
        let mut state = state.0.borrow_mut();
        let registration_id = state.allocate_registration_id();
        state.themes.insert(registration_id, theme);
        state
            .registrations
            .insert(registration_id, Registration { kind, source });
        state.publish_contributions();
        registration_id
    };
    Ok(registration_remover(registration_id, context))
}

/// The theme, or why this version cannot use it.
fn read(
    id: &str,
    source: &JsObject,
    context: &mut Context,
) -> JsResult<Result<PluginThemeContribution, String>> {
    let name = source.get(js_string!("name"), context)?;
    let plain = name.is_string();
    let name = plugin_text(&name, context)?
        .filter(|name| !plain || name.encode_utf16().count() <= NAME_MAX_LENGTH);
    let Some(name) = name else {
        return Ok(Err("invalid name".into()));
    };
    let appearance = source.get(js_string!("appearance"), context)?;
    let appearance = match appearance.as_string() {
        Some(value) if value == js_string!("light") => PluginThemeAppearance::Light,
        Some(value) if value == js_string!("dark") => PluginThemeAppearance::Dark,
        _ => return Ok(Err("appearance must be \"light\" or \"dark\"".into())),
    };
    let Some(palette) = source.get(js_string!("colors"), context)?.as_object() else {
        return Ok(Err("no colors".into()));
    };
    let mut colors = serde_json::Map::new();
    for name in COLORS {
        let color = palette.get(JsString::from(name), context)?;
        if color.is_undefined() {
            continue;
        }
        match color.as_string().map(|color| color.to_std_string_escaped()) {
            Some(color) if is_hex(&color) => colors.insert(name.into(), color.into()),
            _ => return Ok(Err(format!("{name} must be a hex color"))),
        };
    }
    let colors = match serde_json::from_value(colors.into()) {
        Ok(colors) => colors,
        Err(error) => return Ok(Err(error.to_string())),
    };
    warn_unknown(&format!("Theme {id}"), source, &FIELDS, context)?;
    warn_unknown(&format!("Theme {id} colors"), &palette, &COLORS, context)?;
    Ok(Ok(PluginThemeContribution {
        id: id.to_owned(),
        name,
        appearance,
        colors,
    }))
}

fn is_hex(color: &str) -> bool {
    color.strip_prefix('#').is_some_and(|digits| {
        matches!(digits.len(), 3 | 6 | 8) && digits.bytes().all(|digit| digit.is_ascii_hexdigit())
    })
}

fn warn_unknown(
    label: &str,
    source: &JsObject,
    known: &[&str],
    context: &mut Context,
) -> JsResult<()> {
    let keys = source.own_property_keys(context)?.into_iter();
    let unknown: Vec<_> = keys
        .filter_map(|key| match key {
            PropertyKey::String(name) => Some(name.to_std_string_escaped()),
            PropertyKey::Index(index) => Some(index.get().to_string()),
            PropertyKey::Symbol(_) => None,
        })
        .filter(|name| !known.contains(&name.as_str()))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let unknown = unknown.join(", ");
    let message = JsString::from(format!(
        "[Plugins] {label} ignored unknown fields: {unknown}"
    ));
    emit_console(&[message.into()], ConsoleStream::Stderr, context).map(|_| ())
}
