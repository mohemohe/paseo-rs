//! Local editor targets for the header's open-in-editor button. Upstream resolves these in the
//! Electron main process (`desktop/src/editor-targets/registry.ts`), not through the daemon, so
//! the desktop does the same: it looks for the editors' application bundles and commands and
//! opens the workspace directory with macOS `open` or the command, off the UI thread.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver};

use crate::i18n::{Lang, tr, trf};
use crate::state::EditorTarget;

/// How an editor's command takes the workspace, a file and its line.
#[derive(Clone, Copy)]
enum Args {
    /// `<workspace> --goto <file>:<line>`
    Goto,
    /// The same behind Kiro's `ide` subcommand.
    KiroIde,
    /// `<workspace> <file>:<line>`
    Colon,
    /// `--line <line> <workspace> <file>`
    JetBrains,
    /// `<workspace> --line <line> <file>`
    AndroidStudio,
}

struct EditorSpec {
    id: &'static str,
    label: &'static str,
    // macOS application names without the .app suffix, in preference order.
    applications: &'static [&'static str],
    // Command names on PATH, in preference order.
    commands: &'static [&'static str],
    // The command inside the macOS application bundle.
    bundle_commands: &'static [&'static str],
    // The command under `%LOCALAPPDATA%\Programs` or `%ProgramFiles%`.
    windows: &'static [&'static str],
    args: Args,
}

const fn editor(
    id: &'static str,
    label: &'static str,
    applications: &'static [&'static str],
    commands: &'static [&'static str],
    args: Args,
) -> EditorSpec {
    EditorSpec {
        id,
        label,
        applications,
        commands,
        bundle_commands: &[],
        windows: &[],
        args,
    }
}

// The upstream registry, followed by the desktop's macOS Terminal action.
const EDITORS: &[EditorSpec] = &[
    EditorSpec {
        bundle_commands: &["Contents/Resources/app/bin/cursor"],
        windows: &["cursor/resources/app/bin/cursor.cmd", "cursor/Cursor.exe"],
        ..editor("cursor", "Cursor", &["Cursor"], &["cursor"], Args::Goto)
    },
    editor("trae", "Trae", &["Trae"], &["trae"], Args::Goto),
    editor("kiro", "Kiro", &["Kiro"], &["kiro"], Args::KiroIde),
    EditorSpec {
        bundle_commands: &["Contents/Resources/app/bin/code"],
        windows: &["Microsoft VS Code/bin/code.cmd"],
        ..editor(
            "vscode",
            "VS Code",
            &["Visual Studio Code"],
            &["code"],
            Args::Goto,
        )
    },
    EditorSpec {
        bundle_commands: &["Contents/Resources/app/bin/code"],
        windows: &["Microsoft VS Code Insiders/bin/code-insiders.cmd"],
        ..editor(
            "vscode-insiders",
            "VS Code Insiders",
            &["Visual Studio Code - Insiders"],
            &["code-insiders"],
            Args::Goto,
        )
    },
    EditorSpec {
        bundle_commands: &["Contents/Resources/app/bin/codium"],
        windows: &["VSCodium/bin/codium.cmd"],
        ..editor(
            "vscodium",
            "VSCodium",
            &["VSCodium"],
            &["codium"],
            Args::Goto,
        )
    },
    editor(
        "zed",
        "Zed",
        &["Zed"],
        &["zed", "zeditor", "dev.zed.Zed"],
        Args::Colon,
    ),
    EditorSpec {
        bundle_commands: &[
            "Contents/Resources/app/bin/antigravity-ide",
            "Contents/Resources/app/bin/antigravity",
        ],
        ..editor(
            "antigravity",
            "Antigravity",
            &["Antigravity IDE", "Antigravity"],
            &["antigravity-ide", "antigravity"],
            Args::Goto,
        )
    },
    EditorSpec {
        bundle_commands: &["Contents/MacOS/studio"],
        ..editor(
            "android-studio",
            "Android Studio",
            &["Android Studio"],
            &["studio", "studio64"],
            Args::AndroidStudio,
        )
    },
    editor("xcode", "Xcode", &["Xcode"], &[], Args::Goto),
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
        &["idea", "idea64"],
        Args::JetBrains,
    ),
    editor(
        "aqua",
        "Aqua",
        &["Aqua"],
        &["aqua", "aqua64"],
        Args::JetBrains,
    ),
    editor(
        "clion",
        "CLion",
        &["CLion"],
        &["clion", "clion64"],
        Args::JetBrains,
    ),
    editor(
        "datagrip",
        "DataGrip",
        &["DataGrip"],
        &["datagrip", "datagrip64"],
        Args::JetBrains,
    ),
    editor(
        "dataspell",
        "DataSpell",
        &["DataSpell"],
        &["dataspell", "dataspell64"],
        Args::JetBrains,
    ),
    editor(
        "goland",
        "GoLand",
        &["GoLand"],
        &["goland", "goland64"],
        Args::JetBrains,
    ),
    editor(
        "phpstorm",
        "PhpStorm",
        &["PhpStorm"],
        &["phpstorm", "phpstorm64"],
        Args::JetBrains,
    ),
    editor(
        "pycharm",
        "PyCharm",
        &[
            "PyCharm",
            "PyCharm CE",
            "PyCharm Community Edition",
            "PyCharm Professional Edition",
        ],
        &["pycharm", "pycharm64"],
        Args::JetBrains,
    ),
    editor(
        "rider",
        "Rider",
        &["Rider"],
        &["rider", "rider64"],
        Args::JetBrains,
    ),
    editor(
        "rubymine",
        "RubyMine",
        &["RubyMine"],
        &["rubymine", "rubymine64"],
        Args::JetBrains,
    ),
    editor(
        "rustrover",
        "RustRover",
        &["RustRover"],
        &["rustrover", "rustrover64"],
        Args::JetBrains,
    ),
    editor(
        "webstorm",
        "WebStorm",
        &["WebStorm"],
        &["webstorm", "webstorm64"],
        Args::JetBrains,
    ),
    editor("finder", "Finder", &[], &[], Args::Goto),
    editor("explorer", "Explorer", &[], &[], Args::Goto),
    editor("file-manager", "Files", &[], &[], Args::Goto),
    editor("terminal", "Terminal", &["Terminal"], &[], Args::Goto),
];

const OS: &str = std::env::consts::OS;

const fn file_manager_on(os: &str) -> (&'static str, &'static str) {
    match os.as_bytes() {
        b"macos" => ("finder", "Finder"),
        b"windows" => ("explorer", "Explorer"),
        _ => ("file-manager", "Files"),
    }
}

/// The id and name of this system's file manager.
pub(crate) const FILE_MANAGER: (&str, &str) = file_manager_on(OS);

/// Whether an editor target only shows where a file is.
pub(crate) fn reveals_files(id: &str) -> bool {
    id == FILE_MANAGER.0 || id == "terminal"
}

/// Where editors are looked for.
struct Search {
    os: &'static str,
    applications: Vec<PathBuf>,
    commands: Vec<PathBuf>,
    programs: Vec<PathBuf>,
}

impl Search {
    fn host() -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let mut commands: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default();
        commands.retain(|dir| dir.is_absolute());
        let mut search = Self {
            os: OS,
            applications: Vec::new(),
            commands,
            programs: Vec::new(),
        };
        match OS {
            "macos" => {
                search.applications.extend([
                    "/Applications".into(),
                    "/System/Applications".into(),
                    "/System/Applications/Utilities".into(),
                ]);
                search
                    .applications
                    .extend(home.map(|home| home.join("Applications")));
            }
            "windows" => {
                let local = std::env::var_os("LOCALAPPDATA");
                search
                    .programs
                    .extend(local.map(|dir| Path::new(&dir).join("Programs")));
                search
                    .programs
                    .extend(std::env::var_os("ProgramFiles").map(PathBuf::from));
            }
            // Flatpak exports launchers here without putting the directories on PATH.
            _ => {
                let data = std::env::var_os("XDG_DATA_HOME")
                    .filter(|dir| !dir.is_empty())
                    .map(PathBuf::from)
                    .or_else(|| home.map(|home| home.join(".local/share")));
                search
                    .commands
                    .extend(data.map(|dir| dir.join("flatpak/exports/bin")));
                search.commands.push("/var/lib/flatpak/exports/bin".into());
            }
        }
        search
    }

    fn command(&self, spec: &EditorSpec, bundle: Option<&Path>) -> Option<PathBuf> {
        let extensions: &[&str] = if self.os == "windows" {
            &[".exe", ".cmd", ".bat", ".com"]
        } else {
            &[""]
        };
        spec.commands
            .iter()
            .flat_map(|name| self.commands.iter().map(move |dir| (dir, name)))
            .flat_map(|(dir, name)| {
                extensions
                    .iter()
                    .map(move |ext| dir.join(format!("{name}{ext}")))
            })
            .chain(
                bundle
                    .into_iter()
                    .flat_map(|bundle| spec.bundle_commands.iter().map(|path| bundle.join(path))),
            )
            .chain(
                spec.windows
                    .iter()
                    .flat_map(|path| self.programs.iter().map(move |dir| dir.join(path))),
            )
            .find(|path| path.is_file())
    }
}

struct InstalledEditor {
    spec: &'static EditorSpec,
    application: Option<&'static str>,
    bundle: Option<PathBuf>,
    command: Option<PathBuf>,
}

// Keep the exact variant found during startup for workspace and file launches.
static INSTALLED: OnceLock<Vec<InstalledEditor>> = OnceLock::new();

fn installed_editors(search: &Search) -> Vec<InstalledEditor> {
    EDITORS
        .iter()
        .filter_map(|spec| {
            let (application, bundle) = match spec.id {
                "finder" | "explorer" | "file-manager" => {
                    if spec.id != file_manager_on(search.os).0 {
                        return None;
                    }
                    (None, None)
                }
                "terminal" => {
                    if search.os != "macos" {
                        return None;
                    }
                    (Some("Terminal"), None)
                }
                _ => {
                    let found = spec.applications.iter().find_map(|&name| {
                        search
                            .applications
                            .iter()
                            .map(|dir| dir.join(format!("{name}.app")))
                            .find(|path| path.is_dir())
                            .map(|path| (name, path))
                    });
                    let command =
                        search.command(spec, found.as_ref().map(|(_, bundle)| bundle.as_path()));
                    if found.is_none() && command.is_none() {
                        return None;
                    }
                    let (application, bundle) = found.unzip();
                    return Some(InstalledEditor {
                        spec,
                        application,
                        bundle,
                        command,
                    });
                }
            };
            Some(InstalledEditor {
                spec,
                application,
                bundle,
                command: None,
            })
        })
        .collect()
}

fn installed(spec: &EditorSpec) -> Option<&'static InstalledEditor> {
    INSTALLED
        .get()?
        .iter()
        .find(|editor| editor.spec.id == spec.id)
}

/// The macOS application to open `spec` with, if it is one.
fn application(spec: &EditorSpec) -> Option<&'static str> {
    if OS != "macos" {
        return None;
    }
    match installed(spec) {
        Some(editor) => editor.application,
        None => spec.applications.first().copied(),
    }
}

/// Upstream `launchArgs` of each target.
fn launch_args(
    args: Args,
    workspace: Option<&str>,
    file: Option<(&str, Option<u64>)>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if matches!(args, Args::KiroIde) {
        out.push("ide".into());
    }
    let workspace = workspace.map(str::to_owned);
    let Some((path, line)) = file else {
        out.extend(workspace);
        return out;
    };
    let at_line = line.map(|line| format!("{path}:{line}"));
    let line_flag = line.map(|line| ["--line".to_owned(), line.to_string()]);
    match args {
        Args::Goto | Args::KiroIde => {
            out.extend(workspace);
            match at_line {
                Some(location) => out.extend(["--goto".into(), location]),
                None => out.push(path.into()),
            }
        }
        Args::Colon => {
            out.extend(workspace);
            out.push(at_line.unwrap_or_else(|| path.into()));
        }
        Args::JetBrains => {
            out.extend(line_flag.into_iter().flatten());
            out.extend(workspace);
            out.push(path.into());
        }
        Args::AndroidStudio => {
            out.extend(workspace);
            out.extend(line_flag.into_iter().flatten());
            out.push(path.into());
        }
    }
    out
}

/// A process that outlives the desktop, without a console window.
fn detached(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    paseo_core::bounded_command::configure_background_command(&mut command);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// Starts `command` and reports a failure that shows right away. A command that keeps running,
/// such as an editor without a separate launcher, has started.
fn settle(mut command: Command) -> Result<(), String> {
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    for _ in 0..60 {
        match child.try_wait().map_err(|error| error.to_string())? {
            Some(status) if status.success() => return Ok(()),
            Some(status) => return Err(status.to_string()),
            None => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
    let _ = std::thread::Builder::new()
        .name("paseo-desktop-reap-launch".to_owned())
        .spawn(move || child.wait());
    Ok(())
}

/// Shows `path` in the system's file manager: a folder's contents, or where a file is
/// (Electron's `shell.openPath` and `shell.showItemInFolder`). Blocks; run it on a worker.
fn show_in_file_manager(path: &Path, reveal: bool) -> Result<(), String> {
    match OS {
        "macos" => {
            let mut command = Command::new("open");
            if reveal {
                command.arg("-R");
            } else {
                command.args(["-a", "Finder"]);
            }
            settle({
                command.arg(path);
                command
            })
        }
        "windows" => {
            // Explorer reads backslashes only, and exits with 1 even when it opened the window.
            let path = path.to_string_lossy().replace('/', "\\");
            let mut command = detached("explorer");
            if reveal {
                explorer_select(&mut command, &path);
            } else {
                command.arg(path);
            }
            let mut child = command.spawn().map_err(|error| error.to_string())?;
            let _ = child.wait();
            Ok(())
        }
        _ => {
            if reveal && let Some(args) = show_items_args(path) {
                let mut command = detached("dbus-send");
                command.args(args);
                if settle(command).is_ok() {
                    return Ok(());
                }
            }
            let folder = if reveal {
                path.parent().unwrap_or(path)
            } else {
                path
            };
            let mut command = detached("xdg-open");
            command.arg(folder);
            settle(command)
        }
    }
}

#[cfg(windows)]
fn explorer_select(command: &mut Command, path: &str) {
    use std::os::windows::process::CommandExt;
    // Explorer parses its own command line: only the path is quoted.
    command.raw_arg(format!("/select,\"{path}\""));
}

#[cfg(not(windows))]
fn explorer_select(command: &mut Command, path: &str) {
    command.arg(format!("/select,{path}"));
}

/// The `dbus-send` call that selects `path` in the desktop's file manager.
fn show_items_args(path: &Path) -> Option<Vec<String>> {
    let uri = url::Url::from_file_path(path).ok()?;
    Some(vec![
        "--session".into(),
        "--print-reply".into(),
        "--reply-timeout=2000".into(),
        "--dest=org.freedesktop.FileManager1".into(),
        "/org/freedesktop/FileManager1".into(),
        "org.freedesktop.FileManager1.ShowItems".into(),
        // A comma separates array items.
        format!("array:string:{}", uri.as_str().replace(',', "%2C")),
        "string:".into(),
    ])
}

/// Opens a file with the application its type is registered for. Blocks; run it on a worker.
pub(crate) fn open_default_app(path: &Path) -> Result<(), String> {
    let (program, args) = url_open_plan(OS, &path.to_string_lossy());
    if OS != "macos" {
        let mut command = detached(program);
        command.args(args);
        return settle(command);
    }
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

/// Run on a worker. Workspace eligibility for Xcode is checked separately on selection.
pub(crate) fn detect_editors(home: &Path) -> Vec<EditorTarget> {
    let cache = home.join("desktop/editor-icons");
    INSTALLED
        .get_or_init(|| installed_editors(&Search::host()))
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

/// Opens the folder `path` in the editor `editor_id`, at `file` and its line when given. The
/// child is reaped on its own thread so the UI never waits for it.
pub(crate) fn launch(
    lang: Lang,
    editor_id: &str,
    path: &str,
    file: Option<(&str, Option<u64>)>,
) -> Result<Receiver<Result<(), String>>, String> {
    let spec = EDITORS
        .iter()
        .find(|spec| spec.id == editor_id)
        .ok_or_else(|| trf(lang, "不明なエディタです: {0}", &[editor_id]))?;
    let root = PathBuf::from(path);
    if !root.is_dir() {
        return Err(trf(
            lang,
            "ワークスペースのディレクトリが存在しません: {0}",
            &[path],
        ));
    }
    let target = file
        .map(|(file, line)| resolve_file(lang, Some(path), file).map(|file| (file, line)))
        .transpose()?;
    if editor_id == FILE_MANAGER.0 {
        let reveal = target.is_some();
        let shown = target.map_or(root, |(file, _)| file);
        return watch(lang, spec.label, move || {
            show_in_file_manager(&shown, reveal)
        });
    }
    if editor_id == "xcode" {
        return watch_launch(lang, spec.label, move || {
            let document = xcode_project(&root).ok_or_else(|| {
                trf(
                    lang,
                    "Xcode で開けるプロジェクトがありません（{0}）",
                    &[&root.display().to_string()],
                )
            })?;
            let mut command = Command::new("open");
            command.args(["-a", "Xcode"]).arg(document);
            command.args(target.map(|(file, _)| file));
            command.output().map_err(|error| error.to_string())
        });
    }
    let command = installed(spec).and_then(|editor| editor.command.as_ref());
    let application = application(spec);
    // `open` takes no line, so a line goes through the editor's command where there is one.
    if let Some(program) = command.filter(|_| {
        application.is_none() || target.as_ref().is_some_and(|(_, line)| line.is_some())
    }) {
        let target = target
            .as_ref()
            .map(|(file, line)| (file.to_string_lossy(), *line));
        let mut command = detached(program);
        command.args(launch_args(
            spec.args,
            Some(path),
            target.as_ref().map(|(file, line)| (file.as_ref(), *line)),
        ));
        return watch(lang, spec.label, move || settle(command));
    }
    let application = application.ok_or_else(|| trf(lang, "{0}が見つかりません", &[spec.label]))?;
    let mut command = workspace_command(application, &root);
    if spec.id != "terminal" {
        command.args(target.map(|(file, _)| file));
    }
    launch_command(lang, command, spec.label)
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
    watch(lang, label, move || {
        run().and_then(|output| {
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
        })
    })
}

fn watch(
    lang: Lang,
    label: &str,
    run: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<Receiver<Result<(), String>>, String> {
    let (send, receive) = mpsc::channel();
    std::thread::Builder::new()
        .name("paseo-desktop-open-editor".to_owned())
        .spawn(move || {
            let _ = send.send(run());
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
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .ok_or_else(|| tr(lang, "HOME が設定されていません"))?;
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

/// The code editor a reply's file link opens in. A link never opens with its default
/// application: that would launch an `.app`, run a `.command` script or start an installer the
/// reply names. Without a code editor the file manager shows where it is.
fn link_editor(editor_id: Option<&str>) -> Option<&'static EditorSpec> {
    let id = editor_id.filter(|id| !reveals_files(id))?;
    EDITORS.iter().find(|spec| spec.id == id)
}

/// Opens a reply's file link locally (upstream `useAssistantFileLinkActions().open`): in the
/// preferred code editor, or revealed in the file manager.
pub(crate) fn open_file(
    lang: Lang,
    editor_id: Option<&str>,
    workspace: Option<&str>,
    path: &str,
) -> Result<Receiver<Result<(), String>>, String> {
    let resolved = resolve_file(lang, workspace, path)?;
    if let Some(spec) = link_editor(editor_id) {
        if let Some(application) = application(spec) {
            return launch_command(lang, workspace_command(application, &resolved), spec.label);
        }
        if let Some(program) = installed(spec).and_then(|editor| editor.command.as_ref()) {
            let mut command = detached(program);
            command.args(launch_args(
                spec.args,
                None,
                Some((&resolved.to_string_lossy(), None)),
            ));
            return watch(lang, spec.label, move || settle(command));
        }
    }
    watch(lang, FILE_MANAGER.1, move || {
        show_in_file_manager(&resolved, true)
    })
}

// Bare open can launch a workspace that happens to be an application bundle.
fn workspace_command(application: &str, directory: &Path) -> Command {
    let mut command = Command::new("open");
    command.args(["-a", application]).arg(directory);
    command
}

/// The file manager's result matters for the row action. Keep both the directory check and
/// waiting for the system to handle the request off the Rune thread.
pub(crate) fn open_folder(path: String) -> std::io::Result<std::sync::mpsc::Receiver<bool>> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("paseo-desktop-open-folder".to_owned())
        .spawn(move || {
            let directory = Path::new(&path);
            let opened = directory.is_absolute()
                && directory.is_dir()
                && show_in_file_manager(directory, false).is_ok();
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
        let command = workspace_command("Finder", Path::new(path));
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
        let editors = installed_editors(&Search {
            os: "macos",
            applications: vec![root.path().to_owned()],
            commands: Vec::new(),
            programs: Vec::new(),
        });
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
        assert!(launch(Lang::En, "emacs", "/", None).is_err());
        assert!(
            launch(
                Lang::En,
                FILE_MANAGER.0,
                "/definitely/not/a/paseo/workspace",
                None
            )
            .is_err()
        );
    }

    #[test]
    fn registry_matches_upstream_order_with_terminal() {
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
                "explorer",
                "file-manager",
                "terminal"
            ]
        );
    }

    #[test]
    fn linux_and_windows_find_editor_commands_and_their_file_manager() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        let programs = root.path().join("Programs");
        std::fs::create_dir_all(programs.join("Microsoft VS Code/bin")).unwrap();
        std::fs::create_dir(&bin).unwrap();
        for name in ["zeditor", "idea", "goland64.exe"] {
            std::fs::write(bin.join(name), "").unwrap();
        }
        let code = programs.join("Microsoft VS Code/bin/code.cmd");
        std::fs::write(&code, "").unwrap();
        let find = |os| {
            installed_editors(&Search {
                os,
                applications: Vec::new(),
                commands: vec![bin.clone()],
                programs: if os == "windows" {
                    vec![programs.clone()]
                } else {
                    Vec::new()
                },
            })
            .into_iter()
            .map(|editor| (editor.spec.id, editor.command))
            .collect::<Vec<_>>()
        };
        assert_eq!(
            find("linux"),
            [
                ("zed", Some(bin.join("zeditor"))),
                ("intellij-idea", Some(bin.join("idea"))),
                ("file-manager", None),
            ]
        );
        assert_eq!(
            find("windows"),
            [
                ("vscode", Some(code)),
                ("goland", Some(bin.join("goland64.exe"))),
                ("explorer", None),
            ]
        );
    }

    #[test]
    fn editor_commands_take_files_and_lines_like_upstream() {
        let args = |id: &str, file| {
            let spec = EDITORS.iter().find(|spec| spec.id == id).unwrap();
            launch_args(spec.args, Some("/w"), file).join(" ")
        };
        let at = Some(("/w/a b.rs", Some(12)));
        assert_eq!(args("vscode", None), "/w");
        assert_eq!(args("vscode", Some(("/w/a", None))), "/w /w/a");
        assert_eq!(args("vscode", at), "/w --goto /w/a b.rs:12");
        assert_eq!(args("kiro", at), "ide /w --goto /w/a b.rs:12");
        assert_eq!(args("zed", at), "/w /w/a b.rs:12");
        assert_eq!(args("rustrover", at), "--line 12 /w /w/a b.rs");
        assert_eq!(args("android-studio", at), "/w --line 12 /w/a b.rs");
    }

    #[test]
    #[cfg(unix)]
    fn revealed_files_are_named_by_an_escaped_uri() {
        let args = show_items_args(Path::new("/w/a, b.rs")).unwrap();
        assert!(args.contains(&"array:string:file:///w/a%2C%20b.rs".to_owned()));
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
        for id in ["vscode", "zed"] {
            assert_eq!(link_editor(Some(id)).unwrap().id, id);
        }
        for editor in [Some("terminal"), Some(FILE_MANAGER.0), Some("emacs"), None] {
            assert!(link_editor(editor).is_none(), "{editor:?}");
        }
    }
}
