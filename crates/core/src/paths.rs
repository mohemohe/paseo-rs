use std::path::{Component, Path, PathBuf};

/// True when a path string has a definite Windows shape, independent of the
/// host platform. This mirrors the upstream comparison boundary; merely
/// running on Windows is not what decides the comparison mode.
pub fn looks_like_definite_windows_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\');
    let device_namespace = value.starts_with("\\\\?\\") || value.starts_with("//?/");
    let unc = {
        let rest = value
            .strip_prefix("\\\\")
            .or_else(|| value.strip_prefix("//"));
        rest.is_some_and(|rest| {
            let mut parts = rest.split(['\\', '/']).filter(|part| !part.is_empty());
            parts.next().is_some() && parts.next().is_some()
        })
    };
    drive || device_namespace || unc
}

fn strip_windows_namespace_prefix(value: &str) -> String {
    let normalized = value.replace('/', "\\");
    if let Some(rest) = normalized.strip_prefix("\\\\?\\") {
        if let Some(unc) = rest.strip_prefix("UNC\\") {
            return format!("\\\\{unc}");
        }
        return rest.to_owned();
    }
    normalized
}

fn normalize_windows_lexically(value: &str, lowercase: bool) -> String {
    let value = strip_windows_namespace_prefix(value);
    let mut parts = value.split('\\').peekable();
    let mut prefix = String::new();

    if value.starts_with("\\\\") {
        prefix.push_str("\\\\");
        if parts.next() == Some("") && parts.next() == Some("") {
            if let Some(server) = parts.next() {
                prefix.push_str(server);
                prefix.push('\\');
            }
            if let Some(share) = parts.next() {
                prefix.push_str(share);
            }
        }
    } else if value.len() >= 2 && value.as_bytes()[1] == b':' {
        prefix.push_str(&value[..2]);
        if value.as_bytes().get(2) == Some(&b'\\') {
            prefix.push('\\');
            let _ = parts.next();
            let _ = parts.next();
        }
    }

    let mut output = Vec::new();
    for part in parts.filter(|part| !part.is_empty() && *part != ".") {
        if part == ".." {
            if output.pop().is_none() && prefix.is_empty() {
                output.push(part);
            }
        } else {
            output.push(part);
        }
    }

    let mut result = prefix;
    if !output.is_empty() {
        if !result.is_empty() && !result.ends_with('\\') {
            result.push('\\');
        }
        result.push_str(&output.join("\\"));
    }
    if result.len() > 1 {
        while result.ends_with('\\') && !is_windows_root(&result) {
            result.pop();
        }
    }
    if lowercase {
        result.to_lowercase()
    } else {
        result
    }
}

fn is_windows_root(value: &str) -> bool {
    value.len() == 3 && value.as_bytes()[1] == b':' && value.ends_with('\\')
        || value.starts_with("\\\\") && value.matches('\\').count() <= 3
}

fn normalize_posix_lexically(value: &str) -> String {
    let absolute = value.starts_with('/');
    let mut output = Vec::new();
    for part in value
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
    {
        if part == ".." {
            if output.pop().is_none() && !absolute {
                output.push(part);
            }
        } else {
            output.push(part);
        }
    }
    let mut result = if absolute {
        "/".to_owned()
    } else {
        String::new()
    };
    result.push_str(&output.join("/"));
    if result.is_empty() {
        if absolute {
            "/".to_owned()
        } else {
            ".".to_owned()
        }
    } else {
        result
    }
}

fn normalize_path_for_comparison(value: &str, compare_as_windows: bool) -> String {
    if compare_as_windows {
        normalize_windows_lexically(value, true)
    } else {
        normalize_posix_lexically(value)
    }
}

/// String-only path equivalence matching upstream: separators and dot segments
/// normalize, trailing separators are ignored, Windows-looking paths compare
/// case-insensitively, and symlinks are not resolved.
pub fn are_equivalent_paths(left: &str, right: &str) -> bool {
    let windows = looks_like_definite_windows_path(left) || looks_like_definite_windows_path(right);
    normalize_path_for_comparison(left, windows) == normalize_path_for_comparison(right, windows)
}

/// Return the last path segment after either separator flavor.
pub fn last_path_segment(value: &str) -> String {
    value
        .split(['/', '\\'])
        .rfind(|part| !part.is_empty())
        .unwrap_or(value)
        .to_owned()
}

fn realpath_variants(value: &str) -> Vec<String> {
    let mut variants = Vec::new();
    if (!looks_like_definite_windows_path(value) || cfg!(windows))
        && let Ok(path) = std::fs::canonicalize(value)
    {
        variants.push(path.to_string_lossy().into_owned());
    }
    variants
}

fn nearest_existing_ancestor_realpath(value: &str) -> String {
    if !cfg!(windows) && looks_like_definite_windows_path(value) {
        return value.to_owned();
    }
    let mut tail = Vec::new();
    let mut current = PathBuf::from(value);
    loop {
        if let Ok(real) = std::fs::canonicalize(&current) {
            let mut resolved = real;
            for part in tail.iter().rev() {
                resolved.push(part);
            }
            return resolved.to_string_lossy().into_owned();
        }
        let Some(parent) = current.parent().map(Path::to_path_buf) else {
            return value.to_owned();
        };
        if parent == current {
            return value.to_owned();
        }
        if let Some(name) = current.file_name() {
            tail.push(name.to_os_string());
        }
        current = parent;
    }
}

/// Canonical path identity using the nearest existing ancestor for paths that
/// do not exist yet, then the same lexical normalization as path comparison.
pub fn normalize_path_for_identity(value: &str) -> String {
    let canonical = nearest_existing_ancestor_realpath(value);
    normalize_path_for_comparison(&canonical, looks_like_definite_windows_path(&canonical))
}

fn collect_path_variants(value: &str) -> Vec<String> {
    let mut variants = vec![value.to_owned()];
    for real in realpath_variants(value) {
        if !variants.contains(&real) {
            variants.push(real);
        }
    }
    variants
}

/// Lexical relative suffix when `candidate` equals or lies beneath `root`.
/// Windows-looking pairs use Windows normalization and case folding.
pub fn get_relative_path_inside_root(root: &str, candidate: &str) -> Option<String> {
    let windows =
        looks_like_definite_windows_path(root) || looks_like_definite_windows_path(candidate);
    let root = normalize_path_for_comparison(root, windows);
    let candidate = normalize_path_for_comparison(candidate, windows);
    if candidate == root {
        return Some(String::new());
    }
    let separator = if windows { '\\' } else { '/' };
    let prefix = format!("{root}{separator}");
    candidate.strip_prefix(&prefix).map(str::to_owned)
}

pub fn get_realpath_aware_relative_path(root: &str, candidate: &str) -> Option<String> {
    for root_variant in collect_path_variants(root) {
        for candidate_variant in collect_path_variants(candidate) {
            if let Some(relative) = get_relative_path_inside_root(&root_variant, &candidate_variant)
            {
                return Some(relative);
            }
        }
    }
    None
}

pub fn is_realpath_inside_root(root: &str, candidate: &str) -> bool {
    get_realpath_aware_relative_path(root, candidate).is_some()
}

/// Lexically resolve a path against the process current directory. This helper
/// intentionally does not canonicalize symlinks.
pub fn resolve_path_string(value: &str) -> String {
    let path = Path::new(value);
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| Path::new("/").into())
            .join(path)
    };
    let mut normalized = std::path::PathBuf::new();
    for component in resolved.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
        }
    }
    normalized.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_spellings_are_lexically_equivalent() {
        assert!(are_equivalent_paths(
            "C:\\Users\\Paseo\\Repo",
            "c:/users/paseo/repo/."
        ));
        assert!(are_equivalent_paths(
            "\\\\?\\C:\\Users\\Repo",
            "c:/users/repo"
        ));
    }

    #[test]
    fn posix_paths_do_not_case_fold_or_resolve_symlinks() {
        assert!(are_equivalent_paths("/tmp/repo/./", "/tmp//repo"));
        assert!(!are_equivalent_paths("/tmp/Repo", "/tmp/repo"));
    }
}
