use super::{Code, Error, Value, error, json};
use base64::prelude::*;
use std::{fs::File, io::Read, path::Path};

const LIMIT: u64 = 32 * 1024 * 1024;

fn invalid_path() -> Error {
    error(
        Code::BrowserUnsupported,
        "browser_upload only accepts files inside the agent workspace.",
    )
}

fn too_large() -> Error {
    error(
        Code::BrowserUnsupported,
        "browser_upload files exceed the 32 MiB limit.",
    )
}

fn mime_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    match ext.to_ascii_lowercase().as_str() {
        "txt" => "text/plain",
        "csv" => "text/csv",
        "json" => "application/json",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "zip" => "application/zip",
        _ => "",
    }
}

fn read_file(path: &Path, remaining: &mut u64) -> Result<Value, Error> {
    let metadata = path.symlink_metadata().map_err(|_| invalid_path())?;
    if !metadata.is_file() {
        return Err(invalid_path());
    }
    if metadata.len() > *remaining {
        return Err(too_large());
    }
    let file = File::open(path).map_err(|_| invalid_path())?;
    if path.canonicalize().map_err(|_| invalid_path())? != path {
        return Err(invalid_path());
    }
    #[cfg(unix)]
    {
        // Reject a different file substituted between metadata and open.
        use std::os::unix::fs::MetadataExt;
        let opened = file.metadata().map_err(|_| invalid_path())?;
        if opened.dev() != metadata.dev() || opened.ino() != metadata.ino() {
            return Err(invalid_path());
        }
    }
    // Bound the read even if the file grows after the metadata check.
    let mut bytes = Vec::new();
    let size = file
        .take(*remaining + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid_path())?;
    *remaining = remaining.checked_sub(size as u64).ok_or_else(too_large)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(invalid_path)?;
    let mut payload = json!({"name":name, "type":mime_type(path)});
    payload["dataBase64"] = Value::String(BASE64_STANDARD.encode(bytes));
    Ok(payload)
}

/// Keep canonical paths in the host response only. The page needs just basenames and bytes.
pub(super) fn prepare(
    root: Option<&str>,
    cwd: Option<&str>,
    args: &Value,
) -> Result<(Value, Value), Error> {
    let root = root.ok_or_else(|| {
        error(
            Code::BrowserUnsupported,
            "browser_upload is only supported for local workspaces.",
        )
    })?;
    let root = Path::new(root);
    if !root.is_absolute() {
        return Err(invalid_path());
    }
    let root = root.canonicalize().map_err(|_| invalid_path())?;
    let base = match cwd.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dir) => root.join(dir).canonicalize().map_err(|_| invalid_path())?,
        None => root.clone(),
    };
    if !root.is_dir() || !base.starts_with(&root) || !base.is_dir() {
        return Err(invalid_path());
    }

    let mut paths = Vec::new();
    let mut files = Vec::new();
    let mut remaining = LIMIT;
    for path in args["filePaths"].as_array().ok_or_else(invalid_path)? {
        let path = base
            .join(path.as_str().ok_or_else(invalid_path)?)
            .canonicalize()
            .map_err(|_| invalid_path())?;
        if !path.starts_with(&root) {
            return Err(invalid_path());
        }
        paths.push(path.to_str().ok_or_else(invalid_path)?.to_owned());
        files.push(read_file(&path, &mut remaining)?);
    }
    let mut page = json!({"ref":args["ref"]});
    page["files"] = Value::Array(files);
    Ok((page, json!({"ref":args["ref"], "filePaths":paths})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn upload_resolves_paths_and_keeps_directories_private() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dir = root.join("sub");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("a.PNG"), [0, 255]).unwrap();
        fs::write(root.join("b.unknown"), []).unwrap();
        let args = json!({"ref":"@e1", "filePaths":["a.PNG",root.join("b.unknown")]});
        let cwd = format!(" {} ", dir.display());
        let (page, response) = prepare(root.to_str(), Some(&cwd), &args).unwrap();
        assert_eq!(
            page,
            json!({"ref":"@e1","files":[
                {"name":"a.PNG","type":"image/png","dataBase64":"AP8="},
                {"name":"b.unknown","type":"","dataBase64":""}
            ]})
        );
        assert_eq!(
            response,
            json!({"ref":"@e1","filePaths":[dir.join("a.PNG"),root.join("b.unknown")]})
        );
    }

    #[test]
    fn upload_requires_local_regular_files_and_contained_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let outside = temp.path().join("outside");
        fs::write(&outside, "outside").unwrap();
        fs::write(root.join("inside"), "inside").unwrap();
        let args = |path: &str| json!({"ref":"@e1","filePaths":[path]});
        assert_eq!(
            prepare(None, None, &args("inside")).unwrap_err().message,
            "browser_upload is only supported for local workspaces."
        );
        for path in ["../outside", "missing", "."] {
            assert_eq!(
                prepare(root.to_str(), None, &args(path)),
                Err(invalid_path())
            );
        }
        let absolute = root.join("inside");
        assert_eq!(
            prepare(
                root.to_str(),
                temp.path().to_str(),
                &args(absolute.to_str().unwrap())
            ),
            Err(invalid_path())
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
            assert_eq!(
                prepare(root.to_str(), None, &args("escape")),
                Err(invalid_path())
            );
        }
    }

    #[test]
    fn upload_checks_total_size() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("small"), [1]).unwrap();
        File::create(temp.path().join("large"))
            .unwrap()
            .set_len(LIMIT)
            .unwrap();
        let args = json!({"ref":"@e1","filePaths":["small","large"]});
        assert_eq!(
            prepare(temp.path().to_str(), Some(" "), &args),
            Err(too_large())
        );
    }
}
