//! Compatibility at the agent profile boundary (upstream `foldConfigProfiles`).

use std::collections::HashSet;

use paseo_core::config::{AgentProfile, JsonObject};
use serde_json::{Value, json};

fn adapter<'a>(mut provider: &'a str, providers: &'a Value) -> &'a str {
    let mut seen = HashSet::new();
    seen.insert(provider);
    while let Some(base) = providers[provider]["extends"].as_str() {
        if base.is_empty() || !seen.insert(base) {
            break;
        }
        provider = base;
    }
    provider
}

// Check every value before converting any. Hand-edited profiles with an
// unreadable value keep their original keys, whereas client writes fail.
fn convert_codex_options(fields: [Option<&mut JsonObject>; 3]) -> Result<(), String> {
    for options in fields.iter().flatten() {
        if let Some(value) = options.get("fast_mode")
            && !value.is_null()
            && !value.is_boolean()
        {
            return Err("Codex fast_mode must be true, false or null".into());
        }
    }
    for options in fields.into_iter().flatten() {
        if let Some(value) = options.remove("fast_mode") {
            options
                .entry("service_tier")
                .or_insert_with(|| match value.as_bool() {
                    Some(true) => json!("fast"),
                    Some(false) => json!("default"),
                    None => Value::Null,
                });
        }
    }
    Ok(())
}

fn normalize(profile: &mut AgentProfile, claude: bool) {
    if claude && profile.thinking_option_id.as_deref() == Some("ultracode") {
        profile.thinking_option_id = Some("xhigh".into());
        profile
            .options
            .get_or_insert_default()
            .entry("ultracode")
            .or_insert(Value::Bool(true));
    }
    profile.system_prompt = profile
        .system_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
}

pub(super) fn wire_profiles(profiles: &[AgentProfile], providers: &Value) -> Value {
    let mut profiles = profiles.to_vec();
    for profile in &mut profiles {
        let provider = adapter(&profile.provider, providers);
        if provider == "codex" {
            let _ = convert_codex_options([
                profile.feature_values.as_mut(),
                profile.options.as_mut(),
                None,
            ]);
        }
        // On disk, explicit options win over stale legacy values.
        if let Some(mut legacy) = profile.feature_values.take() {
            legacy.extend(profile.options.take().unwrap_or_default());
            profile.options = Some(legacy);
        }
        let claude = provider == "claude";
        normalize(profile, claude);
        profile.feature_values.clone_from(&profile.options);
    }
    json!(profiles)
}

pub(super) fn patch_profiles(
    profiles: &Value,
    stored_wire_profiles: &Value,
    providers: &Value,
) -> Result<Value, String> {
    let mut profiles: Vec<AgentProfile> =
        serde_json::from_value(profiles.clone()).map_err(|e| format!("agentProfiles: {e}"))?;
    for profile in &mut profiles {
        let stored = stored_wire_profiles
            .as_array()
            .into_iter()
            .flatten()
            .find(|old| old["id"] == profile.id);
        if profile.system_prompt.is_none() {
            profile.system_prompt = stored
                .and_then(|old| old["systemPrompt"].as_str())
                .map(str::to_owned);
        }
        let mut previous = stored
            .filter(|old| old["provider"] == profile.provider)
            .and_then(|old| old["options"].as_object())
            .cloned();
        let provider = adapter(&profile.provider, providers);
        if provider == "codex" {
            convert_codex_options([
                profile.feature_values.as_mut(),
                profile.options.as_mut(),
                previous.as_mut(),
            ])?;
        }
        // Legacy editors send only the controls they know. Keep other options
        // unless the client supplied a replacement or switched providers.
        let mut options = profile.options.take().or(previous).unwrap_or_default();
        for (key, value) in profile.feature_values.take().unwrap_or_default() {
            if value.is_null() {
                options.remove(&key);
            } else {
                options.insert(key, value);
            }
        }
        profile.options = (!options.is_empty()).then_some(options);
        let claude = provider == "claude";
        normalize(profile, claude);
    }
    Ok(json!(profiles))
}
