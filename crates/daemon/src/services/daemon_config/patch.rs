//! Pick the supported mutable fields and apply only those edits to the raw
//! document. The persisted schema validates the complete candidate before save.
use std::collections::HashSet;

use paseo_core::config::{JsonObject, ProviderOverride};
use serde_json::{Value, json};

use super::{profiles, speech};

pub(super) fn object<'a>(value: &'a Value, name: &str) -> Result<&'a JsonObject, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{name}: expected an object"))
}

pub(super) fn merge(target: &mut Value, patch: Value) {
    match (target, patch) {
        (Value::Object(base), Value::Object(fields)) => {
            for (key, value) in fields {
                merge(base.entry(key).or_insert(Value::Null), value);
            }
        }
        (target, patch) => *target = patch,
    }
}

pub(super) fn apply(
    raw: &mut Value,
    patch: &Value,
    current: &Value,
    last: &Value,
) -> Result<(), String> {
    object(patch, "config")?;
    for key in [
        "autoArchiveAfterMerge",
        "enableTerminalAgentHooks",
        "appendSystemPrompt",
        "terminalProfiles",
    ] {
        if let Some(value) = patch.get(key) {
            raw["daemon"][key] = value.clone();
        }
    }
    for key in ["resumeOnStartup", "resumePrompt", "idleRuntimeCleanup"] {
        if let Some(value) = patch.get(key) {
            raw["agents"][key] = value.clone();
        }
    }
    for (key, supported) in [
        ("relay", &["enabled", "requireProtectedSecurity"][..]),
        ("usage", &["enabled"]),
        ("mcp", &["injectIntoAgents"]),
        ("browserTools", &["enabled"]),
        ("tools", &["enabled"]),
    ] {
        if let Some(value) = patch.get(key) {
            let fields = object(value, key)?;
            for field in supported {
                if let Some(value) = fields.get(*field) {
                    raw["daemon"][key][*field] = value.clone();
                }
            }
        }
    }
    if let Some(groups) = patch["tools"].get("groups") {
        let fields = object(groups, "tools.groups")?;
        for key in ["orchestration", "schedules", "changeRequests", "browser"] {
            if let Some(value) = fields.get(key) {
                raw["daemon"]["tools"]["groups"][key] = value.clone();
            }
        }
    }
    // Older clients still edit the aliases. Explicit modern fields win.
    if let Some(enabled) = patch["mcp"].get("injectIntoAgents")
        && patch["tools"].get("enabled").is_none()
        && raw["daemon"].get("tools").is_some()
    {
        raw["daemon"]["tools"]["enabled"] = enabled.clone();
    }
    if let Some(enabled) = patch["browserTools"].get("enabled")
        && patch["tools"]["groups"].get("browser").is_none()
        && raw["daemon"]["tools"]["groups"].get("browser").is_some()
    {
        raw["daemon"]["tools"]["groups"]["browser"] = enabled.clone();
    }

    if ["providers", "metadataGeneration", "removeProviders"]
        .iter()
        .any(|k| patch.get(k).is_some())
    {
        apply_providers(raw, patch)?;
    }
    if let Some(profiles) = patch.get("agentProfiles") {
        raw["daemon"]["agentProfiles"] = profiles::patch_profiles(
            profiles,
            &current["agentProfiles"],
            &raw["agents"]["providers"],
        )?;
    }
    if let Some(enabled) = patch.get("pluginsEnabled") {
        raw["pluginsEnabled"] = enabled.clone();
    }
    if let Some(plugins) = patch.get("plugins") {
        // A replacement from an older view must not delete entries another
        // writer installed since the last apply.
        let requested = object(plugins, "plugins")?;
        let previous = object(&last["plugins"], "plugins")?;
        let mut next = current["plugins"].clone();
        for id in previous.keys() {
            if !requested.contains_key(id) {
                next.as_object_mut().unwrap().remove(id);
            }
        }
        for (id, value) in requested {
            let mut source = object(value, "plugins entry")?.clone();
            source.retain(|key, _| matches!(key.as_str(), "source" | "path" | "enabled"));
            let source = Value::Object(source);
            if previous.get(id) != Some(&source) {
                next[id] = source;
            }
        }
        raw["plugins"] = next;
    }
    if let Some(features) = patch.get("features") {
        speech::apply(raw, features)?;
    }
    Ok(())
}

fn apply_providers(raw: &mut Value, patch: &Value) -> Result<(), String> {
    if let Some(providers) = patch.get("providers") {
        for (id, value) in object(providers, "providers")? {
            object(value, "provider")?;
            // Strip unknown incoming fields without stripping existing ones.
            let provider: ProviderOverride = serde_json::from_value(value.clone())
                .map_err(|e| format!("providers.{id}: {e}"))?;
            let mut fields = json!(provider);
            if fields.as_object().is_some_and(JsonObject::is_empty)
                && !value.as_object().unwrap().is_empty()
            {
                continue;
            }
            let target = &mut raw["agents"]["providers"][id];
            if let Some(models) = fields.get_mut("shownModels").and_then(Value::as_array_mut) {
                let mut seen = HashSet::new();
                models.retain(|model| seen.insert(model.clone()));
                if models.is_empty() {
                    fields.as_object_mut().unwrap().remove("shownModels");
                    if let Some(target) = target.as_object_mut() {
                        target.remove("shownModels");
                    }
                }
            }
            merge(target, fields);
        }
    }
    if let Some(metadata) = patch.get("metadataGeneration") {
        let fields = object(metadata, "metadataGeneration")?;
        if let Some(providers) = fields.get("providers") {
            raw["agents"]["metadataGeneration"]["providers"] = providers.clone();
        }
        if let Some(instructions) = fields.get("instructions") {
            let text = instructions
                .as_str()
                .ok_or("metadataGeneration.instructions: expected a string")?
                .trim();
            if !text.is_empty() {
                raw["agents"]["metadataGeneration"]["instructions"] = json!(text);
            } else if let Some(metadata) = raw
                .pointer_mut("/agents/metadataGeneration")
                .and_then(Value::as_object_mut)
            {
                metadata.remove("instructions");
            }
        }
    }
    if let Some(remove) = patch.get("removeProviders") {
        let ids = remove
            .as_array()
            .ok_or("removeProviders: expected an array")?
            .iter()
            .map(|id| {
                id.as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("removeProviders: expected nonempty strings")
            })
            .collect::<Result<HashSet<_>, _>>()?;
        if let Some(providers) = raw
            .pointer_mut("/agents/providers")
            .and_then(Value::as_object_mut)
        {
            providers.retain(|id, _| !ids.contains(id.as_str()));
        }
        if let Some(providers) = raw
            .pointer_mut("/agents/metadataGeneration/providers")
            .and_then(Value::as_array_mut)
        {
            providers.retain(|entry| {
                entry["provider"]
                    .as_str()
                    .is_none_or(|id| !ids.contains(id))
            });
        }
    }
    if let Some(agents) = raw.get_mut("agents").and_then(Value::as_object_mut) {
        for key in ["providers", "metadataGeneration"] {
            if agents
                .get(key)
                .and_then(Value::as_object)
                .is_some_and(JsonObject::is_empty)
            {
                agents.remove(key);
            }
        }
        if agents.is_empty() {
            raw.as_object_mut().unwrap().remove("agents");
        }
    }
    Ok(())
}
