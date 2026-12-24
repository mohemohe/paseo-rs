use serde_json::{Map, Value};

use super::validate::ConfigIssue;

type ShapeValidator = fn(&Map<String, Value>, &str) -> Result<(), ConfigIssue>;

pub(crate) fn validate_config_object_shapes(value: &Value) -> Result<(), ConfigIssue> {
    let root = require_object(value, "")?;
    validate_root_shape(root, "")
}

fn validate_root_shape(root: &Map<String, Value>, _path: &str) -> Result<(), ConfigIssue> {
    optional_object(root, "daemon", "daemon", validate_daemon_shape)?;
    optional_object(root, "app", "app", validate_leaf_shape)?;
    optional_object(
        root,
        "providers",
        "providers",
        validate_speech_providers_shape,
    )?;
    optional_record(
        root,
        "pluginRegistries",
        "pluginRegistries",
        validate_leaf_shape,
    )?;
    optional_record(root, "plugins", "plugins", validate_leaf_shape)?;
    optional_object(root, "worktrees", "worktrees", validate_worktrees_shape)?;
    optional_object(root, "agents", "agents", validate_agents_shape)?;
    optional_object(root, "features", "features", validate_features_shape)?;
    optional_object(root, "log", "log", validate_log_shape)?;
    Ok(())
}

fn validate_daemon_shape(daemon: &Map<String, Value>, path: &str) -> Result<(), ConfigIssue> {
    optional_object(daemon, "mcp", &format!("{path}.mcp"), validate_leaf_shape)?;
    optional_object(
        daemon,
        "tools",
        &format!("{path}.tools"),
        validate_daemon_tools_shape,
    )?;
    optional_object(
        daemon,
        "usage",
        &format!("{path}.usage"),
        validate_leaf_shape,
    )?;
    optional_object(
        daemon,
        "browserTools",
        &format!("{path}.browserTools"),
        validate_leaf_shape,
    )?;
    optional_object(daemon, "git", &format!("{path}.git"), validate_leaf_shape)?;
    optional_object_array(
        daemon,
        "terminalProfiles",
        &format!("{path}.terminalProfiles"),
        validate_leaf_shape,
    )?;
    optional_object_array(
        daemon,
        "agentProfiles",
        &format!("{path}.agentProfiles"),
        validate_agent_profile_shape,
    )?;
    optional_object(daemon, "cors", &format!("{path}.cors"), validate_leaf_shape)?;
    optional_object(
        daemon,
        "relay",
        &format!("{path}.relay"),
        validate_leaf_shape,
    )?;
    optional_object(
        daemon,
        "serviceProxy",
        &format!("{path}.serviceProxy"),
        validate_leaf_shape,
    )?;
    optional_object(daemon, "auth", &format!("{path}.auth"), validate_leaf_shape)?;
    Ok(())
}

fn validate_daemon_tools_shape(tools: &Map<String, Value>, path: &str) -> Result<(), ConfigIssue> {
    optional_object(
        tools,
        "groups",
        &format!("{path}.groups"),
        validate_leaf_shape,
    )
}

fn validate_agent_profile_shape(
    profile: &Map<String, Value>,
    path: &str,
) -> Result<(), ConfigIssue> {
    optional_object(
        profile,
        "featureValues",
        &format!("{path}.featureValues"),
        validate_leaf_shape,
    )?;
    optional_object(
        profile,
        "options",
        &format!("{path}.options"),
        validate_leaf_shape,
    )?;
    Ok(())
}

fn validate_speech_providers_shape(
    providers: &Map<String, Value>,
    path: &str,
) -> Result<(), ConfigIssue> {
    optional_object(
        providers,
        "local",
        &format!("{path}.local"),
        validate_leaf_shape,
    )
}

fn validate_worktrees_shape(worktrees: &Map<String, Value>, path: &str) -> Result<(), ConfigIssue> {
    optional_object(
        worktrees,
        "servicePorts",
        &format!("{path}.servicePorts"),
        validate_leaf_shape,
    )
}

fn validate_agents_shape(agents: &Map<String, Value>, path: &str) -> Result<(), ConfigIssue> {
    optional_record(
        agents,
        "providers",
        &format!("{path}.providers"),
        validate_provider_override_shape,
    )?;
    optional_object(
        agents,
        "metadataGeneration",
        &format!("{path}.metadataGeneration"),
        validate_metadata_generation_shape,
    )?;
    optional_object(
        agents,
        "skills",
        &format!("{path}.skills"),
        validate_agent_skills_shape,
    )?;
    Ok(())
}

fn validate_provider_override_shape(
    provider: &Map<String, Value>,
    path: &str,
) -> Result<(), ConfigIssue> {
    optional_object(provider, "env", &format!("{path}.env"), validate_leaf_shape)?;
    optional_object(
        provider,
        "options",
        &format!("{path}.options"),
        validate_leaf_shape,
    )?;
    optional_object(
        provider,
        "params",
        &format!("{path}.params"),
        validate_leaf_shape,
    )?;
    optional_object(
        provider,
        "instanceSettings",
        &format!("{path}.instanceSettings"),
        validate_leaf_shape,
    )?;
    optional_object_array(
        provider,
        "models",
        &format!("{path}.models"),
        validate_provider_model_shape,
    )?;
    optional_object_array(
        provider,
        "additionalModels",
        &format!("{path}.additionalModels"),
        validate_provider_model_shape,
    )?;
    optional_object(
        provider,
        "paseoTools",
        &format!("{path}.paseoTools"),
        validate_leaf_shape,
    )?;
    Ok(())
}

fn validate_provider_model_shape(
    model: &Map<String, Value>,
    path: &str,
) -> Result<(), ConfigIssue> {
    optional_object_array(
        model,
        "thinkingOptions",
        &format!("{path}.thinkingOptions"),
        validate_leaf_shape,
    )
}

fn validate_metadata_generation_shape(
    metadata: &Map<String, Value>,
    path: &str,
) -> Result<(), ConfigIssue> {
    optional_object_array(
        metadata,
        "providers",
        &format!("{path}.providers"),
        validate_leaf_shape,
    )
}

fn validate_agent_skills_shape(skills: &Map<String, Value>, path: &str) -> Result<(), ConfigIssue> {
    optional_object(
        skills,
        "selection",
        &format!("{path}.selection"),
        validate_leaf_shape,
    )
}

fn validate_features_shape(features: &Map<String, Value>, path: &str) -> Result<(), ConfigIssue> {
    optional_object(
        features,
        "dictation",
        &format!("{path}.dictation"),
        validate_dictation_shape,
    )?;
    optional_object(
        features,
        "voiceMode",
        &format!("{path}.voiceMode"),
        validate_voice_mode_shape,
    )?;
    optional_object(
        features,
        "webUi",
        &format!("{path}.webUi"),
        validate_leaf_shape,
    )?;
    Ok(())
}

fn validate_dictation_shape(dictation: &Map<String, Value>, path: &str) -> Result<(), ConfigIssue> {
    optional_object(
        dictation,
        "stt",
        &format!("{path}.stt"),
        validate_leaf_shape,
    )
}

fn validate_voice_mode_shape(
    voice_mode: &Map<String, Value>,
    path: &str,
) -> Result<(), ConfigIssue> {
    optional_object(
        voice_mode,
        "llm",
        &format!("{path}.llm"),
        validate_leaf_shape,
    )?;
    optional_object(
        voice_mode,
        "stt",
        &format!("{path}.stt"),
        validate_leaf_shape,
    )?;
    optional_object(
        voice_mode,
        "turnDetection",
        &format!("{path}.turnDetection"),
        validate_leaf_shape,
    )?;
    optional_object(
        voice_mode,
        "tts",
        &format!("{path}.tts"),
        validate_leaf_shape,
    )?;
    Ok(())
}

fn validate_log_shape(log: &Map<String, Value>, path: &str) -> Result<(), ConfigIssue> {
    optional_object(
        log,
        "console",
        &format!("{path}.console"),
        validate_leaf_shape,
    )?;
    optional_object(
        log,
        "file",
        &format!("{path}.file"),
        validate_log_file_shape,
    )?;
    Ok(())
}

fn validate_log_file_shape(file: &Map<String, Value>, path: &str) -> Result<(), ConfigIssue> {
    optional_object(
        file,
        "rotate",
        &format!("{path}.rotate"),
        validate_leaf_shape,
    )
}

fn validate_leaf_shape(_object: &Map<String, Value>, _path: &str) -> Result<(), ConfigIssue> {
    Ok(())
}

fn optional_object(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    validate: ShapeValidator,
) -> Result<(), ConfigIssue> {
    let Some(value) = object.get(key) else {
        return Ok(());
    };
    validate(require_object(value, path)?, path)
}

fn optional_record(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    validate: ShapeValidator,
) -> Result<(), ConfigIssue> {
    let Some(value) = object.get(key) else {
        return Ok(());
    };
    let record = require_object(value, path)?;
    for (entry_key, entry_value) in record {
        let entry_path = format!("{path}.{entry_key}");
        validate(require_object(entry_value, &entry_path)?, &entry_path)?;
    }
    Ok(())
}

fn optional_object_array(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    validate: ShapeValidator,
) -> Result<(), ConfigIssue> {
    let Some(value) = object.get(key) else {
        return Ok(());
    };
    let Some(items) = value.as_array() else {
        return Ok(());
    };
    for (index, item) in items.iter().enumerate() {
        let item_path = format!("{path}.{index}");
        validate(require_object(item, &item_path)?, &item_path)?;
    }
    Ok(())
}

fn require_object<'a>(value: &'a Value, path: &str) -> Result<&'a Map<String, Value>, ConfigIssue> {
    value
        .as_object()
        .ok_or_else(|| ConfigIssue::new(path, "expected an object"))
}
