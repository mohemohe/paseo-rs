//! The YAML front matter of a Markdown file (upstream `file-panels/markdown-preview/document.ts`).
use std::sync::LazyLock;

use regex::Regex;
use yaml_serde::Value;

/// The entries of the front matter, in order, and the Markdown below it. A file whose front matter
/// is no mapping is all Markdown.
pub(crate) fn split(source: &str) -> (Vec<(String, String)>, &str) {
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\x{FEFF}?---[ \t]*\r?\n((?s:.*?))\r?\n---[ \t]*(?:\r?\n|$)").unwrap()
    });
    let Some(block) = BLOCK.captures(source) else {
        return (Vec::new(), source);
    };
    let Ok(Value::Mapping(entries)) = yaml_serde::from_str(&block[1]) else {
        return (Vec::new(), source);
    };
    let entries = entries
        .iter()
        .map(|(key, value)| (shown(key), shown(value)));
    (entries.collect(), &source[block[0].len()..])
}

fn shown(value: &Value) -> String {
    if let Value::Sequence(items) = value
        && let Some(items) = items.iter().map(scalar).collect::<Option<Vec<_>>>()
    {
        return items.join(", ");
    }
    scalar(value).unwrap_or_else(|| {
        let nested = yaml_serde::to_string(value).unwrap_or_default();
        nested.trim().to_owned()
    })
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some("null".into()),
        Value::Bool(value) => Some(value.to_string()),
        // As JavaScript writes it: `1.0` is `1`.
        Value::Number(value) if value.is_f64() => value.as_f64().map(|value| value.to_string()),
        Value::Number(value) => Some(value.to_string()),
        Value::String(value) => Some(value.clone()),
        Value::Tagged(tagged) => scalar(&tagged.value),
        Value::Sequence(_) | Value::Mapping(_) => None,
    }
}

#[test]
fn front_matter_is_read_as_a_table_above_the_markdown() {
    let entries = |source| split(source).0;
    let source = "\u{feff}--- \r\ntitle: Notes\r\ntags: [a, 2, true]\r\nversion: 1.0\r\nnone:\r\n\
        nested:\r\n  key: value\r\n---\r\n# Body\n---\n";
    let expected = [
        ("title", "Notes"),
        ("tags", "a, 2, true"),
        ("version", "1"),
        ("none", "null"),
        ("nested", "key: value"),
    ];
    let expected = expected.map(|(key, value)| (key.to_owned(), value.to_owned()));
    assert_eq!(entries(source), expected);
    assert_eq!(split(source).1, "# Body\n---\n");
    assert_eq!(split("---\na: b\n---").1, "");
    for markdown in [
        "# Title\n---\na: b\n---\n",
        "---\njust words\n---\n",
        "---\na: [\n---\n",
        "---\na: b\n",
    ] {
        assert_eq!(split(markdown), (Vec::new(), markdown));
    }
}
