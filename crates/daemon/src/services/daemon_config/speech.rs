//! Per-site settings mirror speech/speech-settings.ts. Credentials are write-only.
use paseo_core::config::FeaturesConfig;
use serde_json::{Value, json};

use super::patch;

pub(super) fn credentials_changed(before: &Value, after: &Value) -> bool {
    [
        ("dictation", "stt"),
        ("voiceMode", "stt"),
        ("voiceMode", "tts"),
    ]
    .into_iter()
    .any(|(feature, site)| before[feature][site]["apiKey"] != after[feature][site]["apiKey"])
}

pub(super) fn wire(features: Option<&FeaturesConfig>) -> Value {
    let mut result = json!({
        "dictation": {"enabled": true, "stt": {"provider":"local"}},
        "voiceMode": {"enabled": false, "stt": {"provider":"local"}, "tts": {"provider":"local"}}
    });
    if let Some(features) = features {
        if let Some(dictation) = &features.dictation {
            patch::merge(&mut result["dictation"], json!(dictation));
        }
        if let Some(voice) = &features.voice_mode {
            patch::merge(&mut result["voiceMode"], json!(voice));
        }
    }
    for path in ["/dictation/stt", "/voiceMode/stt", "/voiceMode/tts"] {
        let site = result.pointer_mut(path).unwrap().as_object_mut().unwrap();
        let key = site.remove("apiKey");
        if site["provider"] == "openai" {
            site.insert(
                "hasApiKey".into(),
                json!(
                    key.as_ref()
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                ),
            );
        }
    }
    if let Some(turn) = result["voiceMode"].get_mut("turnDetection")
        && turn.get("provider").is_none()
    {
        turn["provider"] = json!("local");
    }
    result
}

fn set_field(target: &mut Value, key: &str, value: &Value) {
    let value = match value.as_str() {
        Some(s) => json!(s.trim()),
        None => value.clone(),
    };
    if value.is_null() || value == "" {
        if let Some(fields) = target.as_object_mut() {
            fields.remove(key);
        }
    } else {
        target[key] = value;
    }
}

fn provider_name(value: &Value) -> String {
    value.as_str().unwrap_or("local").trim().to_lowercase()
}

pub(super) fn apply(raw: &mut Value, features: &Value) -> Result<(), String> {
    patch::object(features, "features")?;
    for name in ["dictation", "voiceMode"] {
        let Some(feature) = features.get(name) else {
            continue;
        };
        patch::object(feature, name)?;
        let mut next = raw["features"][name].clone();
        if let Some(enabled) = feature.get("enabled") {
            if !enabled.is_boolean() && !enabled.is_null() {
                return Err(format!("features.{name}.enabled: expected boolean or null"));
            }
            set_field(&mut next, "enabled", enabled);
        }
        for kind in ["stt", "tts", "llm", "turnDetection"] {
            if name == "dictation" && kind != "stt" {
                continue;
            }
            let Some(site) = feature.get(kind) else {
                continue;
            };
            let fields = patch::object(site, kind)?;
            let mut merged = next[kind].clone();
            let speech = matches!(kind, "stt" | "tts");
            if speech
                && site
                    .get("provider")
                    .is_some_and(|v| provider_name(v) != provider_name(&merged["provider"]))
            {
                merged = json!({});
            }
            for (key, value) in fields {
                let supported = match key.as_str() {
                    "provider" => true,
                    "model" => kind != "turnDetection",
                    "apiKey" | "baseUrl" => speech,
                    "language" | "confidenceThreshold" => kind == "stt",
                    "voice" | "speakerId" | "speed" => kind == "tts",
                    _ => false,
                };
                if supported {
                    set_field(&mut merged, key, value);
                }
            }
            if speech {
                if merged.get("provider").is_none() {
                    merged["provider"] = json!("local");
                }
                if merged["provider"] == "local"
                    && let Some(model) = merged["model"].as_str()
                {
                    validate_local_model(kind, model)?;
                }
            }
            if !merged.is_null() {
                next[kind] = merged;
            }
        }
        if !next.is_null() {
            raw["features"][name] = next;
        }
    }
    Ok(())
}

// The persisted schema also accepts hand-edited model IDs, but RPC edits
// are restricted to the upstream local speech catalog.
fn validate_local_model(kind: &str, model: &str) -> Result<(), String> {
    let id = model.to_ascii_lowercase();
    let valid = if kind == "stt" {
        matches!(
            id.as_str(),
            "parakeet-tdt-0.6b-v2-int8"
                | "parakeet-tdt-110m-en-int8"
                | "parakeet-tdt-0.6b-v3-int8"
                | "whisper-tiny-en"
                | "whisper-base"
                | "whisper-turbo"
                | "sense-voice-int8"
                | "dolphin-base-int8"
                | "giga-am-v3-ru"
                | "parakeet-tdt-ctc-0.6b-ja-int8"
        )
    } else {
        matches!(
            id.as_str(),
            "kokoro-en-v0_19"
                | "kokoro-int8-en-v0_19"
                | "kokoro-int8-multi-lang-v1_1"
                | "kitten-nano-en-v0_2-fp16"
                | "piper-en-us-libritts-r"
                | "piper-en-gb-alba"
                | "piper-de-thorsten"
                | "piper-fr-siwis"
                | "piper-es-davefx"
        )
    };
    if valid {
        return Ok(());
    }
    let label = if kind == "stt" {
        "speech-to-text"
    } else {
        "voice"
    };
    Err(format!("Unknown local {label} model: {model}"))
}
