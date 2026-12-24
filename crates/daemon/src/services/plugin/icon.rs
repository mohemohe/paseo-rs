//! SVG files that a plugin ships as icons.
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

const MAX_BYTES: usize = 64 * 1024;

/// Upstream `findSvgIconProblem`: why an SVG is not a self-contained picture.
fn problem(svg: &str) -> Option<&'static str> {
    static DOCUMENT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^\s*<svg[\s>]").expect("valid pattern"));
    static FORBIDDEN: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
        [
            (r"(?i)<script[\s>]", "script elements are not allowed"),
            (
                r"(?i)<foreignObject[\s>]",
                "foreignObject elements are not allowed",
            ),
            (r"(?i)<style[\s>]", "style elements are not allowed"),
            (
                r"(?i)\son[a-z0-9_-]*\s*=",
                "event-handler attributes are not allowed",
            ),
            (r"(?i)javascript\s*:", "javascript URLs are not allowed"),
            (
                r#"(?i)\s(?:href|xlink:href)\s*=\s*(?:["'][^#]|[^\s>#"'])"#,
                "external href references are not allowed",
            ),
        ]
        .map(|(pattern, problem)| (Regex::new(pattern).expect("valid pattern"), problem))
        .into()
    });
    if svg.len() > MAX_BYTES {
        return Some("exceeds 64 KiB");
    }
    if !DOCUMENT.is_match(svg) {
        return Some("not an SVG document");
    }
    let mut forbidden = FORBIDDEN.iter();
    forbidden
        .find(|(pattern, _)| pattern.is_match(svg))
        .map(|(_, problem)| *problem)
}

/// Reads an icon inside the directory of its plugin.
pub(super) fn read(directory: &Path, path: &str) -> Result<String, String> {
    let error = |reason: &str| format!("Invalid plugin provider icon \"{path}\": {reason}");
    let missing = || error("file does not exist or is not a regular file");
    let directory = directory.canonicalize().map_err(|_| missing())?;
    let icon = directory.join(path).canonicalize().map_err(|_| missing())?;
    if !icon.starts_with(&directory) {
        return Err(error("path leaves the plugin directory"));
    }
    if !icon.is_file() {
        return Err(missing());
    }
    let bytes = std::fs::read(icon).map_err(|_| missing())?;
    let svg = String::from_utf8_lossy(&bytes).into_owned();
    match problem(&svg) {
        Some(problem) => Err(error(problem)),
        None => Ok(svg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_self_contained_pictures_inside_the_plugin_are_icons() {
        let root = tempfile::tempdir().unwrap();
        let plugin = root.path().join("plugin");
        std::fs::create_dir(&plugin).unwrap();
        let read = |svg: &str| {
            std::fs::write(plugin.join("icon.svg"), svg).unwrap();
            read(&plugin, "icon.svg")
        };
        let fine = r##"<svg xmlns="http://www.w3.org/2000/svg"><use href="#a"/></svg>"##;
        assert_eq!(read(fine).as_deref(), Ok(fine));
        for svg in [
            "<p>",
            "<svg><script>1</script></svg>",
            r#"<svg onload="1"></svg>"#,
            r#"<svg><image href="https://example.org/a.png"/></svg>"#,
            r#"<svg><image href=""/></svg>"#,
        ] {
            assert!(read(svg).is_err(), "{svg}");
        }
        std::fs::write(root.path().join("outside.svg"), fine).unwrap();
        let outside = super::read(&plugin, "../outside.svg").unwrap_err();
        assert!(outside.contains("leaves the plugin directory"), "{outside}");
        assert!(super::read(&plugin, "missing.svg").is_err());
    }
}
