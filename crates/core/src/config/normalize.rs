use std::collections::HashSet;

use serde_json::{Map, Value};

const BUNDLED_FORMER_ACP_PROVIDERS: [&str; 2] = ["goose", "hermes"];

/// Apply the two load/save boundary normalizations present in upstream:
/// legacy speech credential folding and provider-command migration. The input
/// value itself is never mutated in place by the caller-visible parse path.
pub(crate) fn normalize_config_value(parsed: &Value) -> (Value, Vec<String>) {
    let (mut root, warnings) = normalize_speech_provider_config(parsed);
    normalize_agent_providers_in_root(&mut root);
    (root, warnings)
}

fn normalize_agent_providers_in_root(root: &mut Value) {
    let Some(agents) = root.get_mut("agents").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(providers) = agents.get_mut("providers") else {
        return;
    };
    *providers = normalize_agent_providers(providers);
}

fn normalize_agent_providers(value: &Value) -> Value {
    let Some(object) = value.as_object() else {
        return value.clone();
    };
    let mut raw_providers = object.clone();

    for provider_id in BUNDLED_FORMER_ACP_PROVIDERS {
        let Some(entry) = raw_providers
            .get(provider_id)
            .and_then(Value::as_object)
            .cloned()
        else {
            continue;
        };
        if entry.get("extends") != Some(&Value::String("acp".to_owned())) {
            continue;
        }
        let uses_default_command = match entry.get("command") {
            Some(Value::Array(argv)) => {
                argv.len() == 2
                    && argv[0] == Value::String(provider_id.to_owned())
                    && argv[1] == Value::String("acp".to_owned())
            }
            _ => false,
        };
        let command = entry.get("command").cloned();
        let mut replacement = Map::new();
        for (key, value) in entry {
            if key != "extends" && key != "description" && key != "command" {
                replacement.insert(key, value);
            }
        }
        if let Some(command) = command.filter(|_| !uses_default_command) {
            replacement.insert("command".to_owned(), command);
        }
        raw_providers.insert(provider_id.to_owned(), Value::Object(replacement));
    }

    let has_legacy_entries = raw_providers.values().any(is_legacy_provider_entry);
    if !has_legacy_entries {
        return Value::Object(raw_providers);
    }

    let mut legacy_entries = Map::new();
    let mut normalized_entries = Map::new();
    for (provider_id, provider_value) in raw_providers.clone() {
        if is_legacy_provider_entry(&provider_value) {
            legacy_entries.insert(provider_id, provider_value);
        } else {
            normalized_entries.insert(provider_id, provider_value);
        }
    }

    if !legacy_entries_are_valid(&legacy_entries) {
        return Value::Object(raw_providers);
    }

    let migrated = migrate_legacy_provider_settings(&legacy_entries);
    let mut output = normalized_entries;
    for (provider_id, provider_value) in migrated {
        output.insert(provider_id, provider_value);
    }
    Value::Object(output)
}

fn is_legacy_provider_entry(value: &Value) -> bool {
    value
        .as_object()
        .and_then(|entry| entry.get("command"))
        .and_then(Value::as_object)
        .and_then(|command| command.get("mode"))
        .is_some_and(Value::is_string)
}

fn legacy_entries_are_valid(entries: &Map<String, Value>) -> bool {
    entries.values().all(|entry| {
        let Some(object) = entry.as_object() else {
            return false;
        };
        object.get("command").is_none_or(legacy_command_is_valid)
            && object.get("env").is_none_or(legacy_env_is_valid)
            && object.get("disallowedTools").is_none_or(|tools| {
                tools
                    .as_array()
                    .is_some_and(|items| items.iter().all(Value::is_string))
            })
    })
}

fn legacy_command_is_valid(command: &Value) -> bool {
    let Some(command) = command.as_object() else {
        return false;
    };
    match command.get("mode").and_then(Value::as_str) {
        Some("default") => true,
        Some("append") => command.get("args").is_none_or(|args| {
            args.as_array()
                .is_some_and(|items| items.iter().all(Value::is_string))
        }),
        Some("replace") => command
            .get("argv")
            .and_then(Value::as_array)
            .is_some_and(|argv| {
                !argv.is_empty()
                    && argv
                        .iter()
                        .all(|part| part.as_str().is_some_and(|part| !part.is_empty()))
            }),
        _ => false,
    }
}

fn legacy_env_is_valid(env: &Value) -> bool {
    env.as_object()
        .is_some_and(|entries| entries.values().all(Value::is_string))
}

fn migrate_legacy_provider_settings(entries: &Map<String, Value>) -> Map<String, Value> {
    let mut migrated = Map::new();
    for (provider_id, value) in entries {
        let Some(entry) = value.as_object() else {
            continue;
        };
        let command = entry.get("command").and_then(Value::as_object);
        if command
            .and_then(|command| command.get("mode"))
            .and_then(Value::as_str)
            == Some("append")
        {
            continue;
        }

        let mut next = Map::new();
        if command
            .and_then(|command| command.get("mode"))
            .and_then(Value::as_str)
            == Some("replace")
            && let Some(argv) = command.and_then(|command| command.get("argv")).cloned()
        {
            next.insert("command".to_owned(), argv);
        }
        if let Some(env) = entry.get("env").cloned() {
            next.insert("env".to_owned(), env);
        }
        migrated.insert(provider_id.clone(), Value::Object(next));
    }
    migrated
}

fn normalize_speech_provider_config(parsed: &Value) -> (Value, Vec<String>) {
    if !parsed.is_object() {
        return (parsed.clone(), Vec::new());
    }

    let mut root = parsed.clone();
    let legacy = root
        .get("providers")
        .and_then(Value::as_object)
        .and_then(|providers| providers.get("openai"))
        .and_then(Value::as_object)
        .cloned();
    let mut folded_keys = HashSet::new();

    for (feature, kind) in [
        ("dictation", "stt"),
        ("voiceMode", "stt"),
        ("voiceMode", "tts"),
    ] {
        let site = root
            .get_mut("features")
            .and_then(Value::as_object_mut)
            .and_then(|features| features.get_mut(feature))
            .and_then(Value::as_object_mut)
            .and_then(|feature_config| feature_config.get_mut(kind))
            .and_then(Value::as_object_mut);
        if let Some(site) = site {
            normalize_speech_site(site, kind, legacy.as_ref(), &mut folded_keys);
        }
    }

    let mut warnings = Vec::new();
    if let Some(legacy) = &legacy {
        warnings.extend(discarded_speech_key_warnings(legacy, &folded_keys));
    }

    if let Some(providers) = root.get_mut("providers").and_then(Value::as_object_mut) {
        providers.remove("openai");
        if let Some(local) = providers.get_mut("local").and_then(Value::as_object_mut) {
            local.remove("autoDownload");
        }
    }
    (root, warnings)
}

fn normalize_speech_site(
    site: &mut Map<String, Value>,
    kind: &str,
    legacy: Option<&Map<String, Value>>,
    folded_keys: &mut HashSet<String>,
) {
    let provider = match site.get("provider") {
        Some(Value::String(provider)) => Value::String(provider.trim().to_lowercase()),
        Some(Value::Null) | None => Value::String("local".to_owned()),
        Some(other) => other.clone(),
    };
    let provider_name = provider.as_str().map(str::to_owned);
    site.insert("provider".to_owned(), provider);
    let provider_name = provider_name.as_deref().unwrap_or("");

    if kind == "stt" && provider_name == "local" {
        site.remove("confidenceThreshold");
    }
    if kind == "tts" {
        if provider_name == "local" {
            site.remove("voice");
        }
        if provider_name == "openai" {
            site.remove("speakerId");
            site.remove("speed");
        }
    }
    if provider_name != "openai" {
        return;
    }
    let Some(legacy) = legacy else {
        return;
    };
    let endpoint = legacy.get(kind).and_then(Value::as_object);
    for field in ["apiKey", "baseUrl"] {
        if site.contains_key(field) {
            continue;
        }
        if let Some(value) = endpoint.and_then(|endpoint| endpoint.get(field)).cloned() {
            site.insert(field.to_owned(), value);
            folded_keys.insert(format!("providers.openai.{kind}.{field}"));
        } else if let Some(value) = legacy.get(field).cloned() {
            site.insert(field.to_owned(), value);
            folded_keys.insert(format!("providers.openai.{field}"));
        }
    }
}

fn discarded_speech_key_warnings(
    legacy: &Map<String, Value>,
    folded_keys: &HashSet<String>,
) -> Vec<String> {
    let mut keys = vec![("providers.openai.apiKey".to_owned(), legacy.get("apiKey"))];
    for kind in ["stt", "tts"] {
        keys.push((
            format!("providers.openai.{kind}.apiKey"),
            legacy
                .get(kind)
                .and_then(Value::as_object)
                .and_then(|endpoint| endpoint.get("apiKey")),
        ));
    }

    keys.into_iter()
        .filter(|(path, value)| {
            value.is_some_and(json_truthy) && !folded_keys.contains(path)
        })
        .map(|(path, _)| {
            format!(
                "Dropped {path}: no use site in config.json selects OpenAI; re-enter it when selecting OpenAI."
            )
        })
        .collect()
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}
