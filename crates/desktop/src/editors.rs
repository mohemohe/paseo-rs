//! Local editor targets for the header's open-in-editor button. Upstream resolves these in the
//! Electron main process (`desktop/src/editor-targets/registry.ts`), not through the daemon, so
//! the desktop does the same: it looks for the editors' application bundles and opens the
//! workspace directory with macOS `open`, off the UI thread.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};

use crate::state::EditorTarget;

/// One editor the registry knows: its id, label and macOS application name (`None` for the
/// targets every Mac has).
struct EditorSpec {
    id: &'static str,
    label: &'static str,
    application: Option<&'static str>,
}

/// Upstream's registry order, reduced to the targets this desktop offers.
const EDITORS: [EditorSpec; 5] = [
    EditorSpec {
        id: "vscode",
        label: "VS Code",
        application: Some("Visual Studio Code"),
    },
    EditorSpec {
        id: "cursor",
        label: "Cursor",
        application: Some("Cursor"),
    },
    EditorSpec {
        id: "zed",
        label: "Zed",
        application: Some("Zed"),
    },
    EditorSpec {
        id: "finder",
        label: "Finder",
        application: None,
    },
    EditorSpec {
        id: "terminal",
        label: "Terminal",
        application: Some("Terminal"),
    },
];

fn application_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Applications"),
        PathBuf::from("/System/Applications/Utilities"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(Path::new(&home).join("Applications"));
    }
    dirs
}

/// The editors installed on this Mac, in upstream's order. Finder is always offered; Terminal and
/// the code editors only when their application bundle exists.
pub(crate) fn detect_editors() -> Vec<EditorTarget> {
    let dirs = application_dirs();
    EDITORS
        .iter()
        .filter(|spec| {
            spec.application.is_none_or(|application| {
                dirs.iter()
                    .any(|dir| dir.join(format!("{application}.app")).is_dir())
            })
        })
        .map(|spec| EditorTarget {
            id: spec.id.to_owned(),
            label: spec.label.to_owned(),
        })
        .collect()
}

/// Opens `path` in the editor `editor_id` with macOS `open`. The child is reaped on its own
/// thread so the UI never waits for it.
pub(crate) fn launch(editor_id: &str, path: &str) -> Result<Receiver<Result<(), String>>, String> {
    let spec = EDITORS
        .iter()
        .find(|spec| spec.id == editor_id)
        .ok_or_else(|| format!("Unknown editor: {editor_id}"))?;
    if !Path::new(path).is_dir() {
        return Err(format!("The workspace directory does not exist: {path}"));
    }
    launch_command(
        workspace_command(spec.application, Path::new(path)),
        spec.label,
    )
}

fn launch_command(
    mut command: Command,
    label: &str,
) -> Result<Receiver<Result<(), String>>, String> {
    let child = command
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("Could not start {label}: {error}"))?;
    let (send, receive) = mpsc::channel();
    std::thread::Builder::new()
        .name("paseo-desktop-open-editor".to_owned())
        .spawn(move || {
            let result = child
                .wait_with_output()
                .map_err(|error| error.to_string())
                .and_then(|output| {
                    if output.status.success() {
                        return Ok(());
                    }
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    Err(if !stderr.trim().is_empty() {
                        stderr.trim().to_owned()
                    } else if let Some(code) = output.status.code() {
                        format!("open exited with status {code}")
                    } else {
                        "open was terminated by a signal".to_owned()
                    })
                });
            let _ = send.send(result);
        })
        .map_err(|error| format!("Could not watch {label}: {error}"))?;
    Ok(receive)
}

/// Opens an `https` link in the default browser with macOS `open` (upstream
/// `openExternalUrl`). The child is reaped on its own thread.
pub(crate) fn open_url(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err(format!("Refusing to open a non-https link: {url}"));
    }
    let mut child = Command::new("open")
        .arg(url)
        .spawn()
        .map_err(|error| format!("Could not open {url}: {error}"))?;
    std::thread::Builder::new()
        .name("paseo-desktop-open-url".to_owned())
        .spawn(move || {
            let _ = child.wait();
        })
        .map_err(|error| format!("Could not watch the browser launch: {error}"))?;
    Ok(())
}

/// The file a reply's file link names: `~/` expands to the home directory and a relative path
/// is taken from the workspace directory. It must exist.
pub(crate) fn resolve_file(workspace: Option<&str>, path: &str) -> Result<PathBuf, String> {
    let resolved = if let Some(rest) = path.strip_prefix("~/") {
        let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
        Path::new(&home).join(rest)
    } else if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        let workspace = workspace.ok_or_else(|| format!("No workspace to open {path} from"))?;
        Path::new(workspace).join(path)
    };
    // `open` reads an operand that starts with `-` as an option: only an absolute path (as a
    // relative workspace directory would not give) goes to it.
    if !resolved.is_absolute() {
        return Err(format!("Not an absolute path: {}", resolved.display()));
    }
    if resolved.exists() {
        Ok(resolved)
    } else {
        Err(format!("The file does not exist: {}", resolved.display()))
    }
}

/// The `open` options a reply's file link opens with: `-a <app>` for a code editor, and `-R`
/// (reveal in Finder) otherwise, Finder, Terminal or no editor alike. A link never opens with
/// its default application: `open` would launch an `.app`, run a `.command` script or start an
/// installer the reply names.
fn file_open_args(editor_id: Option<&str>) -> Vec<&'static str> {
    let editor = editor_id.and_then(|id| EDITORS.iter().find(|spec| spec.id == id));
    match editor {
        Some(EditorSpec {
            id,
            application: Some(application),
            ..
        }) if *id != "terminal" => vec!["-a", application],
        _ => vec!["-R"],
    }
}

/// Opens a reply's file link locally (upstream `useAssistantFileLinkActions().open`): in the
/// preferred code editor, or revealed in Finder.
pub(crate) fn open_file(
    editor_id: Option<&str>,
    workspace: Option<&str>,
    path: &str,
) -> Result<(), String> {
    let resolved = resolve_file(workspace, path)?;
    let mut command = Command::new("open");
    command.args(file_open_args(editor_id)).arg(&resolved);
    let mut child = command
        .spawn()
        .map_err(|error| format!("Could not open {}: {error}", resolved.display()))?;
    std::thread::Builder::new()
        .name("paseo-desktop-open-file".to_owned())
        .spawn(move || {
            let _ = child.wait();
        })
        .map_err(|error| format!("Could not watch the file launch: {error}"))?;
    Ok(())
}

// Bare open can launch a workspace that happens to be an application bundle.
fn workspace_command(application: Option<&str>, directory: &Path) -> Command {
    let mut command = Command::new("open");
    command
        .args(["-a", application.unwrap_or("Finder")])
        .arg(directory);
    command
}

/// Finder's exit status matters for the row action. Keep both the directory check and
/// waiting for macOS to handle the request off the Rune thread.
pub(crate) fn open_folder(path: String) -> std::io::Result<std::sync::mpsc::Receiver<bool>> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("paseo-desktop-open-folder".to_owned())
        .spawn(move || {
            let directory = Path::new(&path);
            let opened = directory.is_absolute()
                && directory.is_dir()
                && workspace_command(None, directory)
                    .status()
                    .is_ok_and(|status| status.success());
            let _ = send.send(opened);
        })?;
    Ok(receive)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_script(script: &str) -> Result<(), String> {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        launch_command(command, "test").unwrap().recv().unwrap()
    }

    #[test]
    fn reports_trimmed_stderr() {
        assert_eq!(run_script("echo boom >&2; exit 3").unwrap_err(), "boom");
    }

    #[test]
    fn reports_status_without_stderr() {
        assert_eq!(
            run_script("exit 3").unwrap_err(),
            "open exited with status 3"
        );
    }

    #[test]
    fn reports_success() {
        assert_eq!(run_script("true"), Ok(()));
    }

    #[test]
    fn reports_spawn_failure_immediately() {
        assert!(launch_command(Command::new("/definitely/missing/editor"), "test").is_err());
    }

    #[test]
    fn finder_opens_bundle_directories_explicitly() {
        let path = "/Applications/Example Workspace.app";
        let command = workspace_command(None, Path::new(path));
        assert_eq!(command.get_program(), "open");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["-a", "Finder", path]
        );
    }

    #[test]
    fn finder_is_always_detected_and_unknown_editors_are_refused() {
        let editors = detect_editors();
        assert!(editors.iter().any(|editor| editor.id == "finder"));
        let ids: Vec<&str> = editors.iter().map(|editor| editor.id.as_str()).collect();
        let order: Vec<&str> = EDITORS
            .iter()
            .map(|spec| spec.id)
            .filter(|id| ids.contains(id))
            .collect();
        assert_eq!(ids, order, "detected editors keep the registry order");
        assert!(launch("emacs", "/").is_err());
        assert!(launch("finder", "/definitely/not/a/paseo/workspace").is_err());
    }

    #[test]
    fn file_links_resolve_from_the_workspace_and_must_exist() {
        let dir = std::env::temp_dir().join(format!("paseo-open-file-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).expect("temp dir");
        std::fs::write(dir.join("src/a.rs"), "").expect("temp file");
        let workspace = dir.to_str().expect("utf-8 temp dir");
        assert_eq!(
            resolve_file(Some(workspace), "src/a.rs").ok(),
            Some(dir.join("src/a.rs"))
        );
        assert!(resolve_file(Some(workspace), "src/missing.rs").is_err());
        assert!(resolve_file(None, "src/a.rs").is_err());
        // A relative workspace directory never yields an operand `open` could read as an option.
        assert!(resolve_file(Some("-n"), "src/a.rs").is_err());
        assert!(open_file(Some("vscode"), Some(workspace), "src/missing.rs").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_links_open_in_a_code_editor_or_reveal_and_never_launch() {
        assert_eq!(file_open_args(Some("vscode")), ["-a", "Visual Studio Code"]);
        assert_eq!(file_open_args(Some("zed")), ["-a", "Zed"]);
        for editor in [Some("terminal"), Some("finder"), Some("emacs"), None] {
            assert_eq!(file_open_args(editor), ["-R"], "{editor:?}");
        }
    }
}
