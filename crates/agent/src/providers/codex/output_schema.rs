//! The JSON schemas that Codex takes for the final answer of a turn (upstream
//! `normalizeCodexOutputSchema`).

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

/// Keywords whose value maps names to schemas.
const SCHEMA_MAPS: [&str; 5] = [
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
];

/// Keywords whose value is a schema or an array of schemas.
const SUBSCHEMAS: [&str; 15] = [
    "items",
    "prefixItems",
    "additionalItems",
    "contains",
    "additionalProperties",
    "unevaluatedProperties",
    "unevaluatedItems",
    "propertyNames",
    "allOf",
    "anyOf",
    "oneOf",
    "not",
    "if",
    "then",
    "else",
];

/// Codex refuses objects that allow more than their properties or leave one out.
pub(super) fn normalize(schema: &Value) -> Result<Value, String> {
    let Value::Object(root) = schema else {
        return Err("Codex structured outputs require a JSON object schema.".to_owned());
    };
    let normalized = node(root, "$")?;
    if !is_object(&normalized) {
        return Err("Codex structured outputs require a root object schema.".to_owned());
    }
    Ok(Value::Object(normalized))
}

fn is_object(schema: &Map<String, Value>) -> bool {
    schema.get("properties").is_some_and(Value::is_object)
        || match schema.get("type") {
            Some(Value::String(kind)) => kind == "object",
            Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "object"),
            _ => false,
        }
}

fn subschema(schema: &Value, path: &str) -> Result<Value, String> {
    match schema {
        Value::Object(schema) => node(schema, path).map(Value::Object),
        Value::Array(schemas) => schemas
            .iter()
            .enumerate()
            .map(|(index, entry)| match entry {
                Value::Object(entry) => node(entry, &format!("{path}[{index}]")).map(Value::Object),
                other => Ok(other.clone()),
            })
            .collect(),
        other => Ok(other.clone()),
    }
}

fn node(schema: &Map<String, Value>, path: &str) -> Result<Map<String, Value>, String> {
    let mut normalized = schema.clone();
    for keyword in SCHEMA_MAPS {
        if let Some(Value::Object(schemas)) = normalized.get_mut(keyword) {
            for (name, child) in schemas {
                if let Value::Object(map) = child {
                    *child = Value::Object(node(map, &format!("{path}.{keyword}.{name}"))?);
                }
            }
        }
    }
    for keyword in SUBSCHEMAS {
        if let Some(child) = normalized.get_mut(keyword) {
            *child = subschema(child, &format!("{path}.{keyword}"))?;
        }
    }
    if !is_object(&normalized) {
        return Ok(normalized);
    }
    if *normalized
        .entry("additionalProperties")
        .or_insert(json!(false))
        != false
    {
        return Err(format!(
            "Codex structured outputs require {path} to set additionalProperties to false for object schemas."
        ));
    }
    if let Some(Value::Object(properties)) = normalized.get("properties") {
        let mut seen = BTreeSet::new();
        let existing = normalized.get("required").and_then(Value::as_array);
        let required: Vec<String> = existing
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .chain(properties.keys().map(String::as_str))
            .filter(|name| seen.insert(*name))
            .map(str::to_owned)
            .collect();
        normalized.insert("required".to_owned(), json!(required));
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_are_closed_and_require_every_property() {
        let schema = json!({
            "type": "object",
            "properties": {
                "title": {"type": "string"},
                "files": {"type": "array", "items": {"properties": {"path": {"type": "string"}}}}
            },
            "required": ["title"],
            "anyOf": [{"type": ["object", "null"]}, true]
        });
        assert_eq!(
            normalize(&schema).unwrap(),
            json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string"},
                    "files": {"type": "array", "items": {
                        "properties": {"path": {"type": "string"}},
                        "additionalProperties": false,
                        "required": ["path"]
                    }}
                },
                "required": ["title", "files"],
                "additionalProperties": false,
                "anyOf": [{"type": ["object", "null"], "additionalProperties": false}, true]
            })
        );
    }

    #[test]
    fn schemas_that_codex_cannot_take_say_why() {
        let open = json!({"type": "object", "properties": {
            "a": {"type": "object", "additionalProperties": {"type": "string"}}
        }});
        let error = normalize(&open).unwrap_err();
        assert!(error.contains("$.properties.a"), "{error}");
        for (schema, reason) in [
            (json!({"type": "array"}), "root object"),
            (json!([]), "JSON object"),
        ] {
            let error = normalize(&schema).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }
}
