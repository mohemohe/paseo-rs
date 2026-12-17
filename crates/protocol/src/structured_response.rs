//! Prompt construction, JSON extraction and validation for structured responses.
use serde_json::Value;

pub fn base_prompt(prompt: &str, schema: &Value) -> String {
    format!(
        "{}\n\nYou must respond with JSON only that matches this JSON Schema:\n{schema:#}",
        prompt.trim()
    )
}

pub fn retry_prompt(base: &str, errors: &[String]) -> String {
    format!(
        "{base}\n\nPrevious response was invalid with validation errors:\n- {}\n\nRespond again with JSON only that matches the schema.",
        errors.join("\n- ")
    )
}

pub fn extract(text: &str) -> serde_json::Result<Value> {
    for (i, marker) in text.match_indices("```") {
        let rest = &text[i + marker.len()..];
        if let Some((tag, body)) = rest.split_once('\n')
            && matches!(tag.trim_end(), "" | "json")
            && let Some((json, _)) = body.split_once("\n```")
        {
            return serde_json::from_str(json.trim());
        }
    }
    // Deserialize just one value so trailing prose is harmless.
    for (start, _) in text.match_indices(['{', '[']) {
        let parser = serde_json::Deserializer::from_str(&text[start..]);
        if let Some(Ok(value)) = parser.into_iter::<Value>().next() {
            return Ok(value);
        }
    }
    serde_json::from_str(text.trim())
}

pub fn validate(schema: &Value, value: &Value) -> Vec<String> {
    if !value.is_object() {
        return vec!["(root): must be object".into()];
    }
    let mut errors = Vec::new();
    if let Some(required) = schema["required"].as_array() {
        for key in required.iter().filter_map(Value::as_str) {
            if value.get(key).is_none() {
                errors.push(format!("(root): must have required property '{key}'"));
            }
        }
    }
    if let Some(properties) = schema["properties"].as_object() {
        for (key, rule) in properties {
            let Some(field) = value.get(key) else {
                continue;
            };
            if rule["type"] != "string" {
                continue;
            }
            let Some(text) = field.as_str() else {
                errors.push(format!("/{key}: must be string"));
                continue;
            };
            let length = text.chars().count() as u64;
            if let Some(min) = rule["minLength"].as_u64()
                && length < min
            {
                errors.push(format!("/{key}: must NOT have fewer than {min} characters"));
            }
            if let Some(max) = rule["maxLength"].as_u64()
                && length > max
            {
                errors.push(format!("/{key}: must NOT have more than {max} characters"));
            }
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retry_preserves_schema_and_reports_missing_field() {
        let schema = json!({"type": "object", "required": ["name"]});
        let base = base_prompt("Describe", &schema);
        let errors = validate(&schema, &extract("Answer: {}").unwrap());
        assert_eq!(errors.len(), 1);
        let retry = retry_prompt(&base, &errors);
        assert!(retry.starts_with(&base));
        assert!(retry.contains(&errors[0]));
        assert!(validate(&schema, &extract(r#"{"name":"Paseo"}"#).unwrap()).is_empty());
    }
}
