//! Local editor targets for the header's open-in-editor button. Upstream resolves these in the
//! Electron main process (`desktop/src/editor-targets/registry.ts`), not through the daemon, so
//! the desktop does the same: it looks for the editors' application bundles and opens the
//! workspace directory with macOS `open`, off the UI thread.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver};

use crate::i18n::{Lang, tr, trf};
use crate::state::EditorTarget;

struct EditorSpec {
    id: &'static str,
    label: &'static str,
    // macOS application names without the .app suffix, in preference order.
    applications: &'static [&'static str],
}

const fn editor(
    id: &'static str,
    label: &'static str,
    applications: &'static [&'static str],
) -> EditorSpec {
    EditorSpec {
        id,
        label,
        applications,
    }
}

// The upstream macOS registry, followed by the desktop's Terminal action.
const EDITORS: &[EditorSpec] = &[
    editor("cursor", "Cursor", &["Cursor"]),
    editor("trae", "Trae", &["Trae"]),
    editor("kiro", "Kiro", &["Kiro"]),
    editor("vscode", "VS Code", &["Visual Studio Code"]),
    editor(
        "vscode-insiders",
        "VS Code Insiders",
        &["Visual Studio Code - Insiders"],
    ),
    editor("vscodium", "VSCodium", &["VSCodium"]),
    editor("zed", "Zed", &["Zed"]),
    editor(
        "antigravity",
        "Antigravity",
        &["Antigravity IDE", "Antigravity"],
    ),
    editor("android-studio", "Android Studio", &["Android Studio"]),
    editor("xcode", "Xcode", &["Xcode"]),
    editor(
        "intellij-idea",
        "IntelliJ IDEA",
        &[
            "IntelliJ IDEA",
            "IntelliJ IDEA CE",
            "IntelliJ IDEA Ultimate",
            "IntelliJ IDEA Ultimate Edition",
            "IntelliJ IDEA Community Edition",
        ],
    ),
    editor("aqua", "Aqua", &["Aqua"]),
    editor("clion", "CLion", &["CLion"]),
    editor("datagrip", "DataGrip", &["DataGrip"]),
    editor("dataspell", "DataSpell", &["DataSpell"]),
    editor("goland", "GoLand", &["GoLand"]),
    editor("phpstorm", "PhpStorm", &["PhpStorm"]),
    editor(
        "pycharm",
        "PyCharm",
        &[
            "PyCharm",
            "PyCharm CE",
            "PyCharm Community Edition",
            "PyCharm Professional Edition",
        ],
    ),
    editor("rider", "Rider", &["Rider"]),
    editor("rubymine", "RubyMine", &["RubyMine"]),
    editor("rustrover", "RustRover", &["RustRover"]),
    editor("webstorm", "WebStorm", &["WebStorm"]),
    editor("finder", "Finder", &[]),
    editor("terminal", "Terminal", &["Terminal"]),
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

struct InstalledEditor {
    spec: &'static EditorSpec,
    application: Option<&'static str>,
    bundle: Option<PathBuf>,
}

// Keep the exact variant found during startup for workspace and file launches.
static INSTALLED: OnceLock<Vec<InstalledEditor>> = OnceLock::new();

fn installed_editors(dirs: &[PathBuf]) -> Vec<InstalledEditor> {
    EDITORS
        .iter()
        .filter_map(|spec| {
            let (application, bundle) = match spec.id {
                "finder" => (None, None),
                "terminal" => (Some("Terminal"), None),
                _ => {
                    let (name, bundle) = spec.applications.iter().find_map(|&name| {
                        dirs.iter()
                            .map(|dir| dir.join(format!("{name}.app")))
                            .find(|path| path.is_dir())
                            .map(|path| (name, path))
                    })?;
                    (Some(name), Some(bundle))
                }
            };
            Some(InstalledEditor {
                spec,
                application,
                bundle,
            })
        })
        .collect()
}

fn application(spec: &EditorSpec) -> Option<&'static str> {
    INSTALLED
        .get()
        .and_then(|editors| editors.iter().find(|editor| editor.spec.id == spec.id))
        .and_then(|editor| editor.application)
        .or_else(|| spec.applications.first().copied())
}

/// Run on a worker. Workspace eligibility for Xcode is checked separately on selection.
pub(crate) fn detect_editors(home: &Path) -> Vec<EditorTarget> {
    let cache = home.join("desktop/editor-icons");
    INSTALLED
        .get_or_init(|| installed_editors(&application_dirs()))
        .iter()
        .map(|editor| {
            let spec = editor.spec;
            EditorTarget {
                id: spec.id.to_owned(),
                label: spec.label.to_owned(),
                icon_path: editor
                    .bundle
                    .as_ref()
                    .and_then(|bundle| bundle_icon(bundle, &cache, spec.id)),
            }
        })
        .collect()
}

fn bundle_icon(bundle: &Path, cache: &Path, id: &str) -> Option<PathBuf> {
    let contents = bundle.join("Contents");
    let output = Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleIconFile", "raw", "-o", "-"])
        .arg(contents.join("Info.plist"))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = std::str::from_utf8(&output.stdout).ok()?.trim();
    if Path::new(name).file_name()? != name {
        return None;
    }
    let file = format!("{}.icns", name.strip_suffix(".icns").unwrap_or(name));
    let source = contents.join("Resources").join(file);
    let modified = source.metadata().ok()?.modified().ok()?;
    let png = cache.join(format!("{id}.png"));
    if png
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() > 0 && m.modified().is_ok_and(|t| t > modified))
    {
        return Some(png);
    }
    std::fs::create_dir_all(cache).ok()?;
    let output = Command::new("/usr/bin/sips")
        .args(["-s", "format", "png", "-z", "32", "32"])
        .arg(source)
        .arg("--out")
        .arg(&png)
        .output()
        .ok()?;
    (output.status.success() && png.is_file()).then_some(png)
}

/// Match upstream's tie-breakers within each document type: prefer a project named
/// after the root, then choose alphabetically.
pub(crate) fn xcode_project(root: &Path) -> Option<PathBuf> {
    std::fs::read_dir(root)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let kind = entry.file_type().ok()?;
            let path = entry.path();
            let rank = match path.extension()?.to_str()? {
                "xcworkspace" if kind.is_dir() => 0,
                "xcodeproj" if kind.is_dir() => 1,
                "swift" if kind.is_file() && entry.file_name() == "Package.swift" => 2,
                _ => return None,
            };
            Some((rank, path.file_stem() != root.file_name(), path))
        })
        .min()
        .map(|(_, _, path)| path)
}

/// Opens `path` in the editor `editor_id` with macOS `open`. The child is reaped on its own
/// thread so the UI never waits for it.
pub(crate) fn launch(
    lang: Lang,
    editor_id: &str,
    path: &str,
) -> Result<Receiver<Result<(), String>>, String> {
    let spec = EDITORS
        .iter()
        .find(|spec| spec.id == editor_id)
        .ok_or_else(|| trf(lang, "不明なエディタです: {0}", &[editor_id]))?;
    if !Path::new(path).is_dir() {
        return Err(trf(
            lang,
            "ワークスペースのディレクトリが存在しません: {0}",
            &[path],
        ));
    }
    if editor_id == "xcode" {
        let root = PathBuf::from(path);
        return watch_launch(lang, spec.label, move || {
            let document = xcode_project(&root).ok_or_else(|| {
                trf(
                    lang,
                    "Xcode で開けるプロジェクトがありません（{0}）",
                    &[&root.display().to_string()],
                )
            })?;
            workspace_command(application(spec), &document)
                .output()
                .map_err(|error| error.to_string())
        });
    }
    launch_command(
        lang,
        workspace_command(application(spec), Path::new(path)),
        spec.label,
    )
}

fn launch_command(
    lang: Lang,
    mut command: Command,
    label: &str,
) -> Result<Receiver<Result<(), String>>, String> {
    let child = command.stderr(Stdio::piped()).spawn().map_err(|error| {
        trf(
            lang,
            "{0}を起動できませんでした: {1}",
            &[label, &error.to_string()],
        )
    })?;
    watch_launch(lang, label, move || {
        child.wait_with_output().map_err(|error| error.to_string())
    })
}

fn watch_launch(
    lang: Lang,
    label: &str,
    run: impl FnOnce() -> Result<std::process::Output, String> + Send + 'static,
) -> Result<Receiver<Result<(), String>>, String> {
    let (send, receive) = mpsc::channel();
    std::thread::Builder::new()
        .name("paseo-desktop-open-editor".to_owned())
        .spawn(move || {
            let result = run().and_then(|output| {
                if output.status.success() {
                    return Ok(());
                }
                let stderr = String::from_utf8_lossy(&output.stderr);
                Err(if !stderr.trim().is_empty() {
                    stderr.trim().to_owned()
                } else if let Some(code) = output.status.code() {
                    trf(
                        lang,
                        "open がステータス {0} で終了しました",
                        &[&code.to_string()],
                    )
                } else {
                    tr(lang, "open がシグナルにより終了しました").to_owned()
                })
            });
            let _ = send.send(result);
        })
        .map_err(|error| {
            trf(
                lang,
                "{0}を監視できませんでした: {1}",
                &[label, &error.to_string()],
            )
        })?;
    Ok(receive)
}

/// Opens an `https` link in the system's default browser (upstream `openExternalUrl`).
/// The child is reaped on its own thread.
pub(crate) fn open_url(lang: Lang, url: &str) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err(trf(lang, "HTTPS 以外のリンクは開けません: {0}", &[url]));
    }
    spawn_url(lang, url)
}

pub(crate) fn open_browser_url(lang: Lang, url: &str) -> Result<(), String> {
    let url = crate::browser::validated_url(url)
        .ok_or_else(|| tr(lang, "HTTP または HTTPS の URL を入力してください"))?;
    spawn_url(lang, &url)
}

/// Opens a link in the application registered for its scheme.
pub(crate) fn open_external_app_url(lang: Lang, url: &str) -> Result<(), String> {
    spawn_url(lang, url)
}

/// The program and arguments that hand `url` to the default browser on `os` (a
/// `std::env::consts::OS` value). None of them runs through a shell, so characters such as
/// `&` in an already validated URL stay one argument.
fn url_open_plan(os: &str, url: &str) -> (&'static str, Vec<String>) {
    match os {
        "macos" => ("open", vec![url.to_owned()]),
        "windows" => (
            "rundll32",
            vec!["url.dll,FileProtocolHandler".to_owned(), url.to_owned()],
        ),
        _ => ("xdg-open", vec![url.to_owned()]),
    }
}

fn spawn_url(lang: Lang, url: &str) -> Result<(), String> {
    let (program, args) = url_open_plan(std::env::consts::OS, url);
    let mut child = Command::new(program).args(args).spawn().map_err(|error| {
        trf(
            lang,
            "{0}を開けませんでした: {1}",
            &[url, &error.to_string()],
        )
    })?;
    std::thread::Builder::new()
        .name("paseo-desktop-open-url".to_owned())
        .spawn(move || {
            let _ = child.wait();
        })
        .map_err(|error| {
            trf(
                lang,
                "ブラウザの起動を監視できませんでした: {0}",
                &[&error.to_string()],
            )
        })?;
    Ok(())
}

/// The file a reply's file link names: `~/` expands to the home directory and a relative path
/// is taken from the workspace directory. It must exist.
pub(crate) fn resolve_file(
    lang: Lang,
    workspace: Option<&str>,
    path: &str,
) -> Result<PathBuf, String> {
    let resolved = if let Some(rest) = path.strip_prefix("~/") {
        let home = std::env::var_os("HOME").ok_or_else(|| tr(lang, "HOME が設定されていません"))?;
        Path::new(&home).join(rest)
    } else if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        let workspace = workspace
            .ok_or_else(|| trf(lang, "{0}を開くためのワークスペースがありません", &[path]))?;
        Path::new(workspace).join(path)
    };
    // `open` reads an operand that starts with `-` as an option: only an absolute path (as a
    // relative workspace directory would not give) goes to it.
    if !resolved.is_absolute() {
        return Err(trf(
            lang,
            "絶対パスではありません: {0}",
            &[&resolved.display().to_string()],
        ));
    }
    if resolved.exists() {
        Ok(resolved)
    } else {
        Err(trf(
            lang,
            "ファイルが存在しません: {0}",
            &[&resolved.display().to_string()],
        ))
    }
}

/// The `open` options a reply's file link opens with: `-a <app>` for a code editor, and `-R`
/// (reveal in Finder) otherwise, Finder, Terminal or no editor alike. A link never opens with
/// its default application: `open` would launch an `.app`, run a `.command` script or start an
/// installer the reply names.
fn file_open_args(editor_id: Option<&str>) -> Vec<&'static str> {
    let editor = editor_id.and_then(|id| EDITORS.iter().find(|spec| spec.id == id));
    match editor
        .filter(|spec| spec.id != "terminal")
        .and_then(application)
    {
        Some(name) => vec!["-a", name],
        None => vec!["-R"],
    }
}

/// Opens a reply's file link locally (upstream `useAssistantFileLinkActions().open`): in the
/// preferred code editor, or revealed in Finder.
pub(crate) fn open_file(
    lang: Lang,
    editor_id: Option<&str>,
    workspace: Option<&str>,
    path: &str,
) -> Result<(), String> {
    let resolved = resolve_file(lang, workspace, path)?;
    let mut command = Command::new("open");
    command.args(file_open_args(editor_id)).arg(&resolved);
    let mut child = command.spawn().map_err(|error| {
        trf(
            lang,
            "{0}を開けませんでした: {1}",
            &[&resolved.display().to_string(), &error.to_string()],
        )
    })?;
    std::thread::Builder::new()
        .name("paseo-desktop-open-file".to_owned())
        .spawn(move || {
            let _ = child.wait();
        })
        .map_err(|error| {
            trf(
                lang,
                "ファイルを開く処理を監視できませんでした: {0}",
                &[&error.to_string()],
            )
        })?;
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
        launch_command(Lang::En, command, "test")
            .unwrap()
            .recv()
            .unwrap()
    }

    #[test]
    fn reports_trimmed_stderr() {
        assert_eq!(run_script("echo boom >&2; exit 3").unwrap_err(), "boom");
    }

    #[test]
    fn urls_open_in_each_platforms_default_browser() {
        let url = "https://github.com/mohemohe/paseo-rs/releases?q=a&b=c";
        assert_eq!(url_open_plan("macos", url), ("open", vec![url.to_owned()]));
        assert_eq!(
            url_open_plan("windows", url),
            (
                "rundll32",
                vec!["url.dll,FileProtocolHandler".to_owned(), url.to_owned()]
            )
        );
        assert_eq!(
            url_open_plan("linux", url),
            ("xdg-open", vec![url.to_owned()])
        );
        assert_eq!(
            url_open_plan("freebsd", url),
            ("xdg-open", vec![url.to_owned()])
        );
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
        assert!(
            launch_command(Lang::En, Command::new("/definitely/missing/editor"), "test").is_err()
        );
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
        let root = tempfile::tempdir().unwrap();
        for app in [
            "PyCharm CE",
            "Cursor",
            "IntelliJ IDEA Ultimate",
            "Antigravity",
        ] {
            std::fs::create_dir(root.path().join(format!("{app}.app"))).unwrap();
        }
        let editors = installed_editors(&[root.path().to_owned()]);
        assert_eq!(
            editors.iter().map(|e| e.spec.id).collect::<Vec<_>>(),
            [
                "cursor",
                "antigravity",
                "intellij-idea",
                "pycharm",
                "finder",
                "terminal"
            ]
        );
        assert_eq!(editors[3].application, Some("PyCharm CE"));
        assert!(launch(Lang::En, "emacs", "/").is_err());
        assert!(launch(Lang::En, "finder", "/definitely/not/a/paseo/workspace").is_err());
    }

    #[test]
    fn registry_matches_upstream_macos_order_with_terminal() {
        assert_eq!(
            EDITORS.iter().map(|spec| spec.id).collect::<Vec<_>>(),
            [
                "cursor",
                "trae",
                "kiro",
                "vscode",
                "vscode-insiders",
                "vscodium",
                "zed",
                "antigravity",
                "android-studio",
                "xcode",
                "intellij-idea",
                "aqua",
                "clion",
                "datagrip",
                "dataspell",
                "goland",
                "phpstorm",
                "pycharm",
                "rider",
                "rubymine",
                "rustrover",
                "webstorm",
                "finder",
                "terminal"
            ]
        );
    }

    #[test]
    fn xcode_document_priority_and_ties() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Demo");
        std::fs::create_dir(&root).unwrap();
        assert_eq!(xcode_project(&root), None);
        std::fs::write(root.join("Package.swift"), "").unwrap();
        assert_eq!(xcode_project(&root), Some(root.join("Package.swift")));
        for document in [
            "B.xcodeproj",
            "A.xcodeproj",
            "Demo.xcodeproj",
            "B.xcworkspace",
            "A.xcworkspace",
            "Demo.xcworkspace",
        ] {
            let path = root.join(document);
            std::fs::create_dir(&path).unwrap();
            assert_eq!(xcode_project(&root), Some(path));
        }
    }

    #[test]
    fn file_links_resolve_from_the_workspace_and_must_exist() {
        let dir = std::env::temp_dir().join(format!("paseo-open-file-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).expect("temp dir");
        std::fs::write(dir.join("src/a.rs"), "").expect("temp file");
        let workspace = dir.to_str().expect("utf-8 temp dir");
        assert_eq!(
            resolve_file(Lang::En, Some(workspace), "src/a.rs").ok(),
            Some(dir.join("src/a.rs"))
        );
        assert!(resolve_file(Lang::En, Some(workspace), "src/missing.rs").is_err());
        assert!(resolve_file(Lang::En, None, "src/a.rs").is_err());
        // A relative workspace directory never yields an operand `open` could read as an option.
        assert!(resolve_file(Lang::En, Some("-n"), "src/a.rs").is_err());
        assert!(open_file(Lang::En, Some("vscode"), Some(workspace), "src/missing.rs").is_err());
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
