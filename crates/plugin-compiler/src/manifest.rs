use std::{fs, path::Path};

use serde_json::Value;

use crate::types::{
    CompileError, IoError, ManifestError, ManifestErrorKind, PluginId, PluginManifest, PluginMedia,
    PluginRequirements, SemverRequirement,
};

pub(crate) fn read_manifest(
    directory: &Path,
    expected_id: Option<&PluginId>,
) -> Result<PluginManifest, CompileError> {
    let path = directory.join("paseo-plugin.json");
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(CompileError::Manifest(ManifestError {
                path,
                kind: ManifestErrorKind::Missing,
            }));
        }
        Err(error) => {
            return Err(CompileError::Io(IoError {
                path,
                operation: "stat plugin manifest",
                kind: error.kind(),
                message: error.to_string(),
            }));
        }
    };
    if !metadata.is_file() {
        return Err(CompileError::Manifest(ManifestError {
            path,
            kind: ManifestErrorKind::NotRegularFile,
        }));
    }
    let source = match fs::read_to_string(&path) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(CompileError::Manifest(ManifestError {
                path,
                kind: ManifestErrorKind::Missing,
            }));
        }
        Err(error) => {
            return Err(CompileError::Io(IoError {
                path,
                operation: "read plugin manifest",
                kind: error.kind(),
                message: error.to_string(),
            }));
        }
    };

    let mut manifest = parse_manifest(&source).map_err(|kind| {
        CompileError::Manifest(ManifestError {
            path: path.clone(),
            kind,
        })
    })?;

    if let Some(expected) = expected_id
        && expected != &manifest.id
    {
        return Err(CompileError::Manifest(ManifestError {
            path,
            kind: ManifestErrorKind::ExpectedIdMismatch {
                expected: expected.clone(),
                actual: manifest.id.clone(),
            },
        }));
    }

    // Upstream treats a missing `requirements.paseo` as the pre-0.8 legacy
    // compatibility range. Paseo-rs must not silently execute that legacy shape.
    if manifest
        .requirements
        .as_ref()
        .and_then(|requirements| requirements.paseo.as_ref())
        .is_none()
    {
        return Err(CompileError::Manifest(ManifestError {
            path,
            kind: ManifestErrorKind::LegacyRequirements,
        }));
    }

    // `build` is intentionally only parsed and retained. This compiler has no
    // process-spawning facility and never executes manifest build commands.
    if let Some(build) = &mut manifest.build {
        build.shrink_to_fit();
    }
    Ok(manifest)
}

pub(crate) fn parse_manifest(source: &str) -> Result<PluginManifest, ManifestErrorKind> {
    let value =
        serde_json::from_str::<Value>(source).map_err(|error| ManifestErrorKind::InvalidJson {
            message: error.to_string(),
            line: error.line(),
            column: error.column(),
        })?;
    let object = value
        .as_object()
        .ok_or_else(|| ManifestErrorKind::InvalidField {
            field: "$".to_owned(),
            message: "expected a JSON object".to_owned(),
        })?;

    let id_value = object
        .get("id")
        .ok_or_else(|| ManifestErrorKind::MissingField {
            field: "id".to_owned(),
        })?;
    let id_text = id_value
        .as_str()
        .ok_or_else(|| ManifestErrorKind::InvalidField {
            field: "id".to_owned(),
            message: "expected a string".to_owned(),
        })?;
    let id = PluginId::parse(id_text).map_err(|_| ManifestErrorKind::InvalidId {
        value: id_text.to_owned(),
    })?;

    let name = optional_trimmed_string(object.get("name"), "name")?;
    let description = optional_trimmed_string(object.get("description"), "description")?;
    let icon = match object.get("icon") {
        None => None,
        Some(value) => {
            let text = string_field(value, "icon")?;
            validate_asset_path(text).map_err(|message| ManifestErrorKind::InvalidField {
                field: "icon".to_owned(),
                message,
            })?;
            if !text.to_ascii_lowercase().ends_with(".png") {
                return Err(ManifestErrorKind::InvalidField {
                    field: "icon".to_owned(),
                    message: "expected a relative path to a PNG".to_owned(),
                });
            }
            Some(text.to_owned())
        }
    };

    let media = match object.get("media") {
        None => None,
        Some(value) => {
            let items = value
                .as_array()
                .ok_or_else(|| ManifestErrorKind::InvalidField {
                    field: "media".to_owned(),
                    message: "expected an array".to_owned(),
                })?;
            let mut media = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let field = format!("media[{index}]");
                let text = string_field(item, &field)?;
                if validate_asset_path(text).is_ok() {
                    media.push(PluginMedia::PackagePath(text.to_owned()));
                } else if let Ok(url) = url::Url::parse(text) {
                    if url.scheme() == "https" {
                        media.push(PluginMedia::HttpsUrl(text.to_owned()));
                    } else {
                        return Err(ManifestErrorKind::InvalidField {
                            field,
                            message: "URL media must use the https protocol".to_owned(),
                        });
                    }
                } else {
                    return Err(ManifestErrorKind::InvalidField {
                        field,
                        message: "expected a package-relative asset path or an https URL"
                            .to_owned(),
                    });
                }
            }
            Some(media)
        }
    };

    let requirements = match object.get("requirements") {
        None => None,
        Some(value) => Some(parse_requirements(value)?),
    };

    let build = match object.get("build") {
        None => None,
        Some(value) => Some(parse_build(value)?),
    };

    Ok(PluginManifest {
        id,
        name,
        description,
        icon,
        media,
        requirements,
        build,
    })
}

fn optional_trimmed_string(
    value: Option<&Value>,
    field: &str,
) -> Result<Option<String>, ManifestErrorKind> {
    match value {
        None => Ok(None),
        Some(value) => {
            let text = string_field(value, field)?.trim();
            if text.is_empty() {
                Err(ManifestErrorKind::InvalidField {
                    field: field.to_owned(),
                    message: "expected a non-empty string".to_owned(),
                })
            } else {
                Ok(Some(text.to_owned()))
            }
        }
    }
}

fn string_field<'a>(value: &'a Value, field: &str) -> Result<&'a str, ManifestErrorKind> {
    value
        .as_str()
        .ok_or_else(|| ManifestErrorKind::InvalidField {
            field: field.to_owned(),
            message: "expected a string".to_owned(),
        })
}

fn validate_asset_path(value: &str) -> Result<(), String> {
    let invalid = value.is_empty()
        || value != value.trim()
        || value.starts_with('/')
        || value.ends_with('/')
        || value
            .chars()
            .any(|character| character.is_control() || matches!(character, '\\' | ':' | '?' | '#'))
        || value.split('/').any(|segment| segment == "..")
        || value.split('/').next_back() == Some(".");
    if invalid {
        Err("expected a relative file path inside the plugin package".to_owned())
    } else {
        Ok(())
    }
}

fn parse_requirements(value: &Value) -> Result<PluginRequirements, ManifestErrorKind> {
    let object = value
        .as_object()
        .ok_or_else(|| ManifestErrorKind::InvalidField {
            field: "requirements".to_owned(),
            message: "expected an object".to_owned(),
        })?;
    for key in object.keys() {
        if key != "paseo" && key != "app" {
            return Err(ManifestErrorKind::UnknownRequirement { field: key.clone() });
        }
    }

    let parse_one = |field: &str| -> Result<Option<SemverRequirement>, ManifestErrorKind> {
        match object.get(field) {
            None => Ok(None),
            Some(value) => {
                let text = value
                    .as_str()
                    .ok_or_else(|| ManifestErrorKind::InvalidRequirement {
                        field: field.to_owned(),
                        value: value.to_string(),
                        message: "expected a string".to_owned(),
                    })?;
                SemverRequirement::parse_npm(text)
                    .map(Some)
                    .map_err(|message| ManifestErrorKind::InvalidRequirement {
                        field: field.to_owned(),
                        value: text.to_owned(),
                        message,
                    })
            }
        }
    };

    Ok(PluginRequirements {
        paseo: parse_one("paseo")?,
        app: parse_one("app")?,
    })
}

fn parse_build(value: &Value) -> Result<Vec<Vec<String>>, ManifestErrorKind> {
    let commands = value
        .as_array()
        .ok_or_else(|| ManifestErrorKind::InvalidField {
            field: "build".to_owned(),
            message: "expected an array of argv arrays".to_owned(),
        })?;
    if commands.is_empty() {
        return Err(ManifestErrorKind::InvalidField {
            field: "build".to_owned(),
            message: "expected at least one command".to_owned(),
        });
    }
    let mut result = Vec::with_capacity(commands.len());
    for (command_index, command) in commands.iter().enumerate() {
        let field = format!("build[{command_index}]");
        let argv = command
            .as_array()
            .ok_or_else(|| ManifestErrorKind::InvalidField {
                field: field.clone(),
                message: "expected an argv array".to_owned(),
            })?;
        if argv.is_empty() {
            return Err(ManifestErrorKind::InvalidField {
                field,
                message: "expected at least one argv element".to_owned(),
            });
        }
        let mut command_result = Vec::with_capacity(argv.len());
        for (argument_index, argument) in argv.iter().enumerate() {
            let argument_field = format!("{field}[{argument_index}]");
            let text = string_field(argument, &argument_field)?;
            if text.trim().is_empty() {
                return Err(ManifestErrorKind::InvalidField {
                    field: argument_field,
                    message: "expected a non-empty string".to_owned(),
                });
            }
            command_result.push(text.to_owned());
        }
        result.push(command_result);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::parse_manifest;
    use crate::types::ManifestErrorKind;

    #[test]
    fn parses_fixture_shape() {
        let manifest =
            parse_manifest(r#"{"id":"local-example","requirements":{"paseo":">=0.8.0"}}"#).unwrap();
        assert_eq!(manifest.id.as_str(), "local-example");
        assert_eq!(
            manifest.requirements.unwrap().paseo.unwrap().as_str(),
            ">=0.8.0"
        );
    }

    #[test]
    fn rejects_unknown_requirement_key() {
        let error = parse_manifest(
            r#"{"id":"local-example","requirements":{"paseo":">=0.8.0","typo":">=1"}}"#,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            ManifestErrorKind::UnknownRequirement { .. }
        ));
    }

    #[test]
    fn rejects_invalid_id() {
        let error = parse_manifest(r#"{"id":"Local"}"#).unwrap_err();
        assert!(matches!(error, ManifestErrorKind::InvalidId { .. }));
    }
}
