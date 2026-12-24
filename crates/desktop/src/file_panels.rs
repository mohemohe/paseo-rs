//! Which panel shows a file (upstream `file-panels`): a built-in one, or one a plugin registered
//! with `addFilePanel` for the file's extension or name.
//!
//! A file tab resolves its panel from the file's kind and path, the panel picked for this tab, and
//! the panel remembered for that kind of file. It asks once when a plugin's panel is one of several.
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use paseo_plugin_ui::{
    FilePanelInput, NeutralUiTree, PluginFilePanel, PluginFileTarget, PluginIcon,
};
use rune::{Color, El, Tx, col, el, icon, row, text};
use rune_kit::{Dialog, Kit, Menu, MenuEntry, MenuItem};

use crate::State;
use crate::bridge::BridgeCommand;
use crate::i18n::{Lang, tr, trf};
use crate::state::file_tab::{self, Model};
use crate::state::{ActiveTab, Page, WorkspaceTab, WorkspaceTabSlot, update_settings};
use crate::theme::{Theme, type_scale};
use crate::{icons, plugin_icons, view::action_button};

/// One file tab a plugin's panel shows, or showed before the tab was hidden.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilePanelMount {
    pub plugin_id: String,
    pub panel_id: String,
    pub workspace_id: String,
    pub workspace_name: String,
    pub input: FilePanelInput,
}

/// What the file tabs of this window show through plugins.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilePanelMounts {
    pub panels: Vec<FilePanelMount>,
    /// Every open file tab, with its workspace and the path it shows now. A panel that leaves an
    /// open one may still save its edits; closing the tab drops them.
    pub tabs: BTreeMap<String, (String, String)>,
}

impl FilePanelMount {
    /// The panel and its tab, which identify the instance within its plugin.
    pub(crate) fn key(&self) -> (String, String) {
        (self.panel_id.clone(), self.input.tab_id.clone())
    }
}

/// One plugin's file panels, and what each draws in its tabs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FilePanelsSnapshot {
    pub panels: Vec<PluginFilePanel>,
    /// By [`FilePanelMount::key`].
    pub trees: BTreeMap<(String, String), DrawnTree>,
}

/// `Err` is the message of a panel that failed to draw.
pub(crate) type DrawnTree = Result<Arc<NeutralUiTree>, String>;

/// A panel called its tab's `setModified` or `setTitle`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileTabUpdate {
    pub plugin_id: String,
    pub tab_id: String,
    pub modified: Option<bool>,
    /// An empty title is the file's name again.
    pub title: Option<String>,
}

/// UI-side state shared by all file tabs.
#[derive(Default)]
pub(crate) struct FilePanels {
    /// The mounts last sent to the supervisor of this connection.
    sent: RefCell<FilePanelMounts>,
    /// Whether the tab menu shows its "open with" page.
    pub(crate) open_with: bool,
    /// The selector whose menu is open in the settings.
    settings_menu: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileKind {
    Text,
    Image,
    Binary,
}

const IMAGE_EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "svg"];

/// The kind of a file whose contents the tab did not get.
pub(crate) fn unread_kind(path: &str, binary: bool) -> FileKind {
    if binary {
        FileKind::Binary
    } else if IMAGE_EXTENSIONS.contains(&extension(path).as_str()) {
        FileKind::Image
    } else {
        FileKind::Text
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Choice {
    #[default]
    None,
    /// The file was opened at a line, which the built-in panel shows.
    Builtin,
    Panel(String),
}

/// Names a tab for as long as it is open, also when its file is renamed.
struct TabId(u64);

impl Default for TabId {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// How one file tab picks its panel, and what that panel said about the tab.
#[derive(Default)]
pub(crate) struct TabPanel {
    id: TabId,
    /// Known once the file was read.
    pub(crate) kind: Option<FileKind>,
    /// Counts the times the tab was opened with its file.
    revision: u64,
    choice: Choice,
    /// Set the first time the tab is on screen with something to ask, so it asks at most once.
    asked: Cell<bool>,
    picker: Cell<bool>,
    /// The panel selected in the picker, unless it is still the one the tab shows.
    picked: Option<String>,
    remember: bool,
    /// Whether a panel with a preview shows the file's source instead.
    source: bool,
    /// How far the Markdown preview is scrolled.
    pub(crate) preview_offset: Rc<Cell<f32>>,
    /// A panel stays mounted from the first time its tab is on screen.
    shown: Cell<bool>,
    modified: bool,
    title: Option<String>,
}

impl TabPanel {
    pub(crate) fn tab_id(&self) -> String {
        format!("file:{}", self.id.0)
    }

    pub(crate) fn opened(&mut self, line: bool) {
        self.revision += 1;
        if line {
            self.source = true;
            self.choose(Choice::Builtin);
            self.forget_report();
        }
    }

    pub(crate) fn modified(&self) -> bool {
        self.modified
    }

    pub(crate) fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    fn choose(&mut self, choice: Choice) {
        self.picker.set(false);
        self.choice = choice;
    }

    /// What a panel said about its tab goes with it. Returns whether it had said anything.
    fn forget_report(&mut self) -> bool {
        std::mem::take(&mut self.modified) | self.title.take().is_some()
    }
}

/// The rendered view of a text file, which its panel shows instead of the source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Preview {
    Markdown,
    Html,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FilePanel<'a> {
    /// A text file with a preview.
    Rendered(Preview),
    Image,
    Source,
    Plugin(&'a str, &'a PluginFilePanel),
}

/// The built-in panels that render a file, which come before those of plugins.
const RENDERING: [FilePanel<'static>; 3] = [
    FilePanel::Rendered(Preview::Markdown),
    FilePanel::Rendered(Preview::Html),
    FilePanel::Image,
];

impl FilePanel<'_> {
    /// As upstream stores it in `filePanelAssociations`.
    pub(crate) fn id(&self) -> String {
        match self {
            Self::Rendered(Preview::Markdown) => "builtin:markdown".into(),
            Self::Rendered(Preview::Html) => "builtin:html".into(),
            Self::Image => "builtin:image".into(),
            Self::Source => "builtin:source".into(),
            Self::Plugin(plugin, panel) => format!("plugin:{plugin}/{}", panel.id),
        }
    }

    fn builtin(&self) -> bool {
        !matches!(self, Self::Plugin(..))
    }

    fn label(&self, lang: Lang) -> String {
        let (title, owner) = match self {
            Self::Rendered(Preview::Markdown) => ("Markdown", "Paseo"),
            Self::Rendered(Preview::Html) => ("HTML", "Paseo"),
            Self::Image => (tr(lang, "画像"), "Paseo"),
            Self::Source => (tr(lang, "ソース"), "Paseo"),
            Self::Plugin(plugin, panel) => (panel.title.as_str(), *plugin),
        };
        format!("{title} — {owner}")
    }

    fn glyph(&self, state: &State, t: &Theme) -> El {
        match self {
            Self::Rendered(Preview::Markdown) => {
                icon(&icons::FILE_TEXT, 16.).color(t.foreground_muted)
            }
            Self::Rendered(Preview::Html) => {
                let code = PluginIcon::Named("FileCode".into());
                plugin_icons::glyph(state, Some(&code), 16., t.foreground_muted)
            }
            Self::Image => icon(&icons::IMAGE, 16.).color(t.foreground_muted),
            Self::Source => icon(&icons::CODE, 16.).color(t.foreground_muted),
            Self::Plugin(_, panel) => {
                plugin_icons::glyph(state, panel.icon.as_ref(), 16., t.foreground_muted)
            }
        }
    }

    fn matches(&self, name: &str, extension: &str) -> bool {
        match self {
            Self::Rendered(Preview::Markdown) => ["md", "markdown"].contains(&extension),
            Self::Rendered(Preview::Html) => ["html", "htm"].contains(&extension),
            Self::Image => IMAGE_EXTENSIONS.contains(&extension),
            Self::Source => true,
            Self::Plugin(_, panel) => {
                panel.filenames.iter().any(|file| file == name)
                    || panel
                        .extensions
                        .iter()
                        .any(|entry| entry.to_lowercase() == extension)
            }
        }
    }
}

/// Paseo asks which panel opens a file only when a plugin's panel is one of several.
fn asks(candidates: &[FilePanel<'_>]) -> bool {
    candidates.len() > 1 && candidates.iter().any(|panel| !panel.builtin())
}

fn basename(path: &str) -> &str {
    path.trim().rsplit(['/', '\\']).next().unwrap_or_default()
}

fn extension(path: &str) -> String {
    basename(path)
        .rsplit_once('.')
        .map_or_else(String::new, |(_, extension)| extension.to_lowercase())
}

/// Which files an association is for: `ext:<extension>` or `name:<filename>`.
fn selector_label(selector: &str) -> String {
    match selector.split_once(':') {
        Some(("name", name)) => name.to_owned(),
        Some((_, extension)) => format!(".{extension}"),
        None => selector.to_owned(),
    }
}

pub(crate) struct Resolution<'a> {
    /// None when nothing here shows such a file.
    pub(crate) panel: Option<FilePanel<'a>>,
    /// In the order a tab prefers them.
    pub(crate) candidates: Vec<FilePanel<'a>>,
    pub(crate) selector: String,
    /// The remembered one of the candidates.
    associated: Option<String>,
    /// The choice of this tab is one of the candidates.
    chosen: bool,
}

impl Resolution<'_> {
    fn is(&self, id: &str) -> bool {
        self.panel.as_ref().is_some_and(|panel| panel.id() == id)
    }

    fn remembered(&self) -> bool {
        self.associated.as_deref().is_some_and(|id| self.is(id))
    }
}

fn resolve<'a>(
    path: &str,
    kind: FileKind,
    plugins: impl Iterator<Item = FilePanel<'a>>,
    associations: &BTreeMap<String, String>,
    choice: &Choice,
) -> Resolution<'a> {
    let (name, extension) = (basename(path), extension(path));
    let builtin = match kind {
        FileKind::Image => Some(FilePanel::Image),
        FileKind::Text => RENDERING.into_iter().find(|panel| {
            matches!(panel, FilePanel::Rendered(_)) && panel.matches(name, &extension)
        }),
        FileKind::Binary => None,
    };
    let mut candidates = Vec::from_iter(builtin);
    candidates.extend(plugins.filter(|panel| panel.matches(name, &extension)));
    // A panel that renders a text file shows its source too.
    if kind == FileKind::Text && builtin.is_none() {
        candidates.push(FilePanel::Source);
    }
    let by_name = candidates.iter().any(|panel| {
        matches!(panel, FilePanel::Plugin(_, panel) if panel.filenames.iter().any(|file| file == name))
    });
    let selector = if by_name {
        format!("name:{name}")
    } else {
        format!("ext:{extension}")
    };
    let find = |id: &String| candidates.iter().find(|panel| panel.id() == *id).copied();
    let associated = associations.get(&selector).and_then(find);
    let chosen = match choice {
        Choice::None => None,
        Choice::Builtin => candidates.iter().find(|panel| panel.builtin()).copied(),
        Choice::Panel(id) => find(id),
    };
    Resolution {
        panel: chosen.or(associated).or(candidates.first().copied()),
        candidates,
        selector,
        associated: associated.map(|panel| panel.id()),
        chosen: chosen.is_some(),
    }
}

/// The scroll container key of the file's Markdown preview.
pub(crate) fn preview_viewport_key(workspace: &str, path: &str) -> String {
    format!("file-preview-{workspace}-{path}")
}

/// The directory the relative links and images of a file are in.
pub(crate) fn directory(file: &Model) -> String {
    let path = absolute_path(&file.target());
    let end = path.rfind(['/', '\\']).unwrap_or_default();
    path[..end.max(1).min(path.len())].to_owned()
}

/// Names the file from its root: a relative path is one of the directory the tab reads it from.
fn absolute_path(target: &PluginFileTarget) -> String {
    let PluginFileTarget { cwd, path } = target;
    if path.starts_with('~') || crate::file_links::is_absolute_link_path(path) {
        return path.clone();
    }
    format!("{}/{path}", cwd.trim_end_matches(['/', '\\']))
}

impl State {
    fn plugin_file_panels(&self) -> impl Iterator<Item = FilePanel<'_>> {
        self.plugin_runtime_snapshots.iter().flat_map(|plugin| {
            let panels = plugin.file_panels.panels.iter();
            panels.map(|panel| FilePanel::Plugin(&plugin.plugin_id, panel))
        })
    }

    /// Whether a plugin has a panel for the file, whatever the file's kind.
    pub(crate) fn plugin_opens_file(&self, path: &str) -> bool {
        let (name, extension) = (basename(path), extension(path));
        self.plugin_file_panels()
            .any(|panel| panel.matches(name, &extension))
    }

    fn resolve_file<'a>(&'a self, path: &str, file: &Model) -> Option<Resolution<'a>> {
        Some(resolve(
            path,
            file.panel.kind?,
            self.plugin_file_panels(),
            &self.settings.file_panel_associations,
            &file.panel.choice,
        ))
    }

    pub(crate) fn file_resolution(&self, path: &str) -> Option<Resolution<'_>> {
        self.resolve_file(path, self.file_tab(path)?)
    }

    /// The preview the file's panel has, and whether it shows that instead of the source.
    pub(crate) fn file_preview(&self, path: &str) -> Option<(Preview, bool)> {
        let FilePanel::Rendered(preview) = self.file_resolution(path)?.panel? else {
            return None;
        };
        // Only a native web view renders a page.
        if preview == Preview::Html && !self.browser_webview_available {
            return None;
        }
        Some((preview, !self.file_tab(path)?.panel.source))
    }

    /// Whether the tab is open and would render its file as a page.
    pub(crate) fn renders_page(&self, tab_id: &str) -> bool {
        let mut files = self.files.iter();
        files.any(|((_, path), file)| {
            file.panel.tab_id() == tab_id
                && self
                    .resolve_file(path, file)
                    .is_some_and(|now| now.panel == Some(FilePanel::Rendered(Preview::Html)))
        })
    }

    /// Switches a file between its preview and its source, each where it was scrolled.
    pub(crate) fn show_file_source(&mut self, path: &str, source: bool, tx: &mut Tx) {
        let workspace = self.selected_workspace.clone();
        let Some(file) = self.files.get_mut(&(workspace.clone(), path.to_owned())) else {
            return;
        };
        if file.panel.source == source {
            return;
        }
        file.panel.source = source;
        if source {
            let offset = file.viewport.get().map_or(0., |viewport| viewport.offset);
            tx.scroll_to_y(file_tab::source_viewport_key(&workspace, path), offset);
        } else {
            let offset = file.panel.preview_offset.get();
            tx.scroll_to_y(preview_viewport_key(&workspace, path), offset);
        }
    }

    /// What the plugin's panel draws in the file's tab, when one shows it. The tree is missing
    /// until the panel was mounted.
    pub(crate) fn plugin_file_view(&self, path: &str) -> Option<(&str, Option<&DrawnTree>)> {
        let Some(FilePanel::Plugin(plugin_id, panel)) = self.file_resolution(path)?.panel else {
            return None;
        };
        let key = (panel.id.clone(), self.file_tab(path)?.panel.tab_id());
        let mut plugins = self.plugin_runtime_snapshots.iter();
        let plugin = plugins.find(|plugin| plugin.plugin_id == plugin_id)?;
        Some((plugin_id, plugin.file_panels.trees.get(&key)))
    }

    /// Notes which file tabs are on screen, and tells the supervisor which of them plugins show.
    /// Called on every view build; only a change is sent.
    pub(crate) fn sync_file_panels(&self) {
        let used = self.plugin_file_panels().next().is_some();
        if !used && self.file_panels.sent.borrow().tabs.is_empty() {
            return;
        }
        if self.page == Page::Workspace && self.remote_agent.is_none() {
            let panes = self.selected_workspace_layout().into_iter();
            for (pane, _) in panes.flat_map(|layout| layout.panes()) {
                if let Some(WorkspaceTabSlot::Other(WorkspaceTab::File { path })) = &pane.selected
                    && let Some(file) = self.file_tab(path)
                {
                    file.panel.shown.set(true);
                }
            }
            if let ActiveTab::Other(WorkspaceTab::File { path }) = &self.active_tab
                && let Some(file) = self.file_tab(path)
            {
                file.panel.shown.set(true);
                self.offer_file_panels(path, file);
            }
        }
        if !self.live_mode || !self.is_connected() {
            return;
        }
        let mounts = self.file_panel_mounts();
        let mut sent = self.file_panels.sent.borrow_mut();
        if *sent != mounts
            && self.bridge_commands.as_ref().is_some_and(|commands| {
                let command = BridgeCommand::PluginFilePanels(mounts.clone());
                commands.send(command).is_ok()
            })
        {
            *sent = mounts;
        }
    }

    fn offer_file_panels(&self, path: &str, file: &Model) {
        if file.panel.asked.get() {
            return;
        }
        if let Some(resolution) = self.resolve_file(path, file)
            && asks(&resolution.candidates)
        {
            file.panel.asked.set(true);
            let open = resolution.associated.is_none() && !resolution.chosen;
            file.panel.picker.set(open);
        }
    }

    fn file_panel_mounts(&self) -> FilePanelMounts {
        let tabs = self.files.iter();
        let tabs = tabs.map(|(key, file)| (file.panel.tab_id(), key.clone()));
        let tabs = tabs.collect();
        let shown = self.files.iter().filter(|(_, file)| file.panel.shown.get());
        let asking = self.file_discard.as_ref();
        let panels = shown
            .filter_map(|((workspace_id, path), file)| {
                let workspace = self.workspaces.iter().find(|ws| ws.id == *workspace_id)?;
                let FilePanel::Plugin(plugin_id, panel) = self.resolve_file(path, file)?.panel?
                else {
                    return None;
                };
                let target = file.target();
                Some(FilePanelMount {
                    plugin_id: plugin_id.to_owned(),
                    panel_id: panel.id.clone(),
                    workspace_id: workspace_id.clone(),
                    workspace_name: workspace.name.clone(),
                    input: FilePanelInput {
                        tab_id: file.panel.tab_id(),
                        path: path.clone(),
                        absolute_path: absolute_path(&target),
                        target,
                        line: file.opened_lines,
                        revision: file.panel.revision,
                        hold_writes: asking.is_some_and(|tab| tab.is(workspace_id, path)),
                    },
                })
            })
            .collect();
        FilePanelMounts { panels, tabs }
    }

    pub(crate) fn apply_file_tab_update(&mut self, update: FileTabUpdate) {
        let mut files = self.files.iter();
        let Some((key, _)) = files.find(|(_, file)| file.panel.tab_id() == update.tab_id) else {
            return;
        };
        let key = key.clone();
        let owner = self
            .resolve_file(&key.1, &self.files[&key])
            .and_then(|resolution| resolution.panel);
        if !matches!(owner, Some(FilePanel::Plugin(plugin, _)) if plugin == update.plugin_id) {
            return;
        }
        let Some(file) = self.files.get_mut(&key) else {
            return;
        };
        if let Some(modified) = update.modified {
            file.panel.modified = modified;
        }
        if let Some(title) = update.title {
            file.panel.title = Some(title).filter(|title| !title.is_empty());
        }
        self.publish_unsaved();
    }

    /// Forgets what panels that are gone said about their tabs.
    pub(crate) fn reconcile_file_panels(&mut self) {
        let mut changed = false;
        for file in self.files.values_mut() {
            let tab = file.panel.tab_id();
            let mounted = self.plugin_runtime_snapshots.iter().any(|plugin| {
                let mut trees = plugin.file_panels.trees.iter();
                trees.any(|((_, mounted), tree)| *mounted == tab && tree.is_ok())
            });
            changed |= !mounted && file.panel.forget_report();
        }
        if changed {
            self.publish_unsaved();
        }
    }

    /// A new connection starts a new supervisor with nothing mounted.
    pub(crate) fn reset_file_panels(&mut self) {
        self.file_panels = FilePanels::default();
        for file in self.files.values_mut() {
            file.panel.forget_report();
        }
        self.publish_unsaved();
    }

    fn file_panel_mut(&mut self, path: &str) -> Option<&mut TabPanel> {
        let key = (self.selected_workspace.clone(), path.to_owned());
        Some(&mut self.files.get_mut(&key)?.panel)
    }

    fn open_file_with(&mut self, path: &str, panel: String) {
        // The panel that is already shown keeps its edits, so its tab stays marked.
        let shown = self.file_resolution(path).and_then(|now| now.panel);
        let kept = shown.is_some_and(|shown| shown.id() == panel);
        if let Some(tab) = self.file_panel_mut(path) {
            tab.choose(Choice::Panel(panel));
            if !kept {
                tab.forget_report();
            }
            self.publish_unsaved();
        }
    }

    fn remember_file_panel(&mut self, selector: String, panel: Option<String>) {
        update_settings(self, |settings| {
            match panel {
                Some(panel) => settings.file_panel_associations.insert(selector, panel),
                None => settings.file_panel_associations.remove(&selector),
            };
        });
    }

    /// Remembers the panel the tab shows, or forgets it when it already is the remembered one.
    fn toggle_file_association(&mut self, path: &str) {
        let Some(resolution) = self.file_resolution(path) else {
            return;
        };
        let Some(panel) = resolution.panel.map(|panel| panel.id()) else {
            return;
        };
        let (selector, forget) = (resolution.selector.clone(), resolution.remembered());
        if forget && let Some(tab) = self.file_panel_mut(path) {
            // Forgetting must not move the tab off the panel it shows.
            tab.choice = Choice::Panel(panel.clone());
        }
        self.remember_file_panel(selector, (!forget).then_some(panel));
    }

    /// The path of the shown file tab while it asks which panel to use.
    fn asking_file(&self) -> Option<&str> {
        let (path, _) = self.shown_file()?;
        (self.page == Page::Workspace && self.file_tab(path)?.panel.picker.get()).then_some(path)
    }

    fn confirm_file_picker(&mut self, path: &str) {
        let Some(resolution) = self.file_resolution(path) else {
            return;
        };
        let (selector, shown) = (resolution.selector.clone(), resolution.panel);
        let shown = shown.map(|panel| panel.id());
        let Some(tab) = self.file_panel_mut(path) else {
            return;
        };
        let (picked, remember) = (tab.picked.take(), std::mem::take(&mut tab.remember));
        let Some(panel) = picked.or(shown) else {
            return;
        };
        if remember {
            self.remember_file_panel(selector, Some(panel.clone()));
        }
        self.open_file_with(path, panel);
    }
}

/// The outline of a radio or checkbox, legible on the dialog.
fn mark(checked: bool, t: &Theme) -> Color {
    if checked {
        t.accent
    } else {
        t.foreground_muted.alpha(0.5)
    }
}

/// Asks which of several panels opens the shown file, over the one already showing.
pub(crate) fn picker(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let lang = state.settings.lang();
    let Some(path) = state.asking_file() else {
        return;
    };
    let (Some(resolution), Some(file)) = (state.file_resolution(path), state.file_tab(path)) else {
        return;
    };
    if !asks(&resolution.candidates) {
        return;
    }
    let title = match resolution.selector.split_once(':') {
        Some(("name", name)) => trf(lang, "{0} を開くアプリ", &[name]),
        _ => trf(lang, ".{0} ファイルを開くアプリ", &[&extension(path)]),
    };
    let radios = resolution
        .candidates
        .iter()
        .enumerate()
        .map(|(index, panel)| {
            let id = panel.id();
            let label = panel.label(lang);
            let selected = match &file.panel.picked {
                Some(picked) => *picked == id,
                None => resolution.is(&id),
            };
            let dot = el()
                .size(18., 18.)
                .center()
                .radius(9.)
                .border(1., mark(selected, t));
            let dot = if selected {
                dot.child(el().size(8., 8.).radius(4.).fill(t.accent))
            } else {
                dot
            };
            let path = path.to_owned();
            let option = row()
                .key(format!("file-panel-option-{id}"))
                .role("radio")
                .label(label.clone())
                .checked(selected)
                .focusable(true)
                .w_full()
                .center_y()
                .gap(12.)
                .px(16.)
                .py(12.)
                .hover_fill(t.surface_hover)
                .child(dot)
                .child(panel.glyph(state, t))
                .child(
                    text(label)
                        .font(type_scale::base())
                        .color(t.foreground)
                        .shrink()
                        .min_w(0.)
                        .truncate(),
                )
                .on_press(move |state: &mut State| {
                    if let Some(tab) = state.file_panel_mut(&path) {
                        tab.picked = Some(id.clone());
                    }
                });
            if index == 0 {
                option
            } else {
                option.border_sides([1., 0., 0., 0.], t.border)
            }
        });
    let (toggled, used, closed) = (path.to_owned(), path.to_owned(), path.to_owned());
    let options = col()
        .key("file-panel-options")
        .role("radiogroup")
        .label(title.clone())
        .w_full()
        .radius(8.)
        .border(1., t.border)
        .clip_rounded(8.)
        .fill(t.surface1)
        .children(radios);
    let checked = file.panel.remember;
    let square = el()
        .size(18., 18.)
        .center()
        .radius(4.)
        .border(1., mark(checked, t));
    let square = if checked {
        square.child(icon(&icons::CHECK, 14.).color(t.accent))
    } else {
        square
    };
    let remember = row()
        .key("file-panel-remember")
        .role("checkbox")
        .label(tr(lang, "今後は確認しない"))
        .checked(checked)
        .focusable(true)
        .center_y()
        .gap(12.)
        .px(16.)
        .py(8.)
        .child(square)
        .child(
            text(tr(lang, "今後は確認しない"))
                .font(type_scale::base())
                .color(t.foreground),
        )
        .on_press(move |state: &mut State| {
            if let Some(tab) = state.file_panel_mut(&toggled) {
                tab.remember = !tab.remember;
            }
        });
    Dialog::new("file-panel-picker", title)
        .open(true)
        .width(420.)
        .fit()
        .child(col().w_full().gap(8.).pb(8.).child(options).child(remember))
        .footer(
            action_button(
                "file-panel-use",
                tr(lang, "使用"),
                tr(lang, "使用"),
                true,
                t.accent,
                t.accent_foreground,
                move |state: &mut State, _: &mut Tx| state.confirm_file_picker(&used),
            )
            .default_button(),
        )
        .on_close(move |state: &mut State| {
            if let Some(tab) = state.file_panel_mut(&closed) {
                tab.picker.set(false);
            }
        })
        .build(kit, layer);
}

/// The tab menu's "open with" page, for a file with several panels.
pub(crate) fn open_with(state: &State, path: &str, key: &str, t: &Theme) -> Option<MenuItem> {
    let lang = state.settings.lang();
    let resolution = state.file_resolution(path)?;
    if resolution.candidates.len() < 2 {
        return None;
    }
    let mut entries: Vec<MenuEntry> = resolution
        .candidates
        .iter()
        .map(|panel| {
            let (id, path) = (panel.id(), path.to_owned());
            MenuEntry::item(
                MenuItem::new(panel.label(lang))
                    .key(format!("{key}-{id}"))
                    .lead(panel.glyph(state, t))
                    .checked(resolution.is(&id))
                    .on_select(move |state: &mut State| {
                        crate::tab_menu::dismiss(state);
                        state.open_file_with(&path, id.clone());
                    }),
            )
        })
        .collect();
    let always = match resolution.selector.split_once(':') {
        Some(("name", name)) => trf(lang, "{0} に常に使用", &[name]),
        _ => trf(lang, ".{0} に常に使用", &[&extension(path)]),
    };
    let path = path.to_owned();
    entries.push(MenuEntry::Separator);
    entries.push(MenuEntry::item(
        MenuItem::new(always)
            .key(format!("{key}-always"))
            .checked(resolution.remembered())
            .on_select(move |state: &mut State| {
                crate::tab_menu::dismiss(state);
                state.toggle_file_association(&path);
            }),
    ));
    Some(
        MenuItem::new(tr(lang, "このアプリで開く…"))
            .key(key.to_owned())
            .submenu(entries, state.file_panels.open_with)
            .on_select(|state: &mut State| state.file_panels.open_with = true)
            .on_submenu(|state: &mut State, open| state.file_panels.open_with = open),
    )
}

/// One kind of file worth configuring in the settings.
struct SettingsRow<'a> {
    selector: String,
    candidates: Vec<FilePanel<'a>>,
    associated: Option<String>,
}

/// Every selector where Paseo would ask, and every one with a remembered panel, so that it can
/// always be changed or forgotten.
fn settings_rows<'a>(
    plugins: &[FilePanel<'a>],
    associations: &BTreeMap<String, String>,
) -> Vec<SettingsRow<'a>> {
    let mut selectors: BTreeSet<String> = associations.keys().cloned().collect();
    for panel in plugins {
        let FilePanel::Plugin(_, panel) = panel else {
            continue;
        };
        let extensions = panel.extensions.iter();
        selectors.extend(extensions.map(|extension| format!("ext:{}", extension.to_lowercase())));
        selectors.extend(panel.filenames.iter().map(|name| format!("name:{name}")));
    }
    let rows = selectors.into_iter().map(|selector| {
        let (name, extension) = match selector.split_once(':') {
            Some(("name", name)) => (name, extension(name)),
            Some((_, extension)) => ("", extension.to_owned()),
            None => ("", selector.clone()),
        };
        let matches = |panel: &FilePanel<'_>| panel.matches(name, &extension);
        let mut candidates = Vec::new();
        candidates.extend(RENDERING.into_iter().filter(matches));
        let builtin = !candidates.is_empty();
        candidates.extend(plugins.iter().copied().filter(matches));
        candidates.extend((!builtin).then_some(FilePanel::Source));
        SettingsRow {
            associated: associations.get(&selector).cloned(),
            candidates,
            selector,
        }
    });
    rows.filter(|row| asks(&row.candidates) || row.associated.is_some())
        .collect()
}

/// The settings' rows: which panel opens each kind of file, for those more than one panel claims.
pub(crate) fn settings(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> Vec<El> {
    let lang = state.settings.lang();
    let plugins: Vec<_> = state.plugin_file_panels().collect();
    let rows = settings_rows(&plugins, &state.settings.file_panel_associations);
    rows.into_iter()
        .map(|row| settings_row(state, row, lang, t, kit, layer))
        .collect()
}

fn settings_row(
    state: &State,
    setting: SettingsRow<'_>,
    lang: Lang,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let SettingsRow {
        selector,
        candidates,
        associated,
    } = setting;
    let label = selector_label(&selector);
    let value = match &associated {
        None => tr(lang, "毎回確認する").to_owned(),
        Some(id) => candidates
            .iter()
            .find(|panel| panel.id() == *id)
            .map_or_else(
                || tr(lang, "接続中のホストにありません").to_owned(),
                |panel| panel.label(lang),
            ),
    };
    let open = state.file_panels.settings_menu.as_ref() == Some(&selector);
    let pressed = selector.clone();
    let trigger = row()
        .key(format!("settings-file-panel-{selector}"))
        .role("button")
        .label(format!("{label}: {value}"))
        .focusable(true)
        .expanded(open)
        .center_y()
        .gap(12.)
        .px(12.)
        .py(6.)
        .radius(6.)
        .fill(t.surface2)
        .hover_fill(t.surface_hover)
        .child(text(value).font(type_scale::base()).color(t.foreground))
        .child(icon(&icons::CHEVRON_DOWN, 16.).color(t.foreground_muted))
        .on_press(move |state: &mut State| {
            state.file_panels.settings_menu = (!open).then(|| pressed.clone());
        });
    let mut menu = Menu::new(format!("settings-file-panel-menu-{selector}"))
        .label(label.clone())
        .trigger(trigger)
        .open(open)
        .min_width(260.);
    for panel in &candidates {
        let (id, selector) = (panel.id(), selector.clone());
        menu = menu.item(
            MenuItem::new(panel.label(lang))
                .key(format!("settings-file-panel-{selector}-{id}"))
                .lead(panel.glyph(state, t))
                .checked(associated.as_ref() == Some(&id))
                .on_select(move |state: &mut State| {
                    state.file_panels.settings_menu = None;
                    state.remember_file_panel(selector.clone(), Some(id.clone()));
                }),
        );
    }
    let menu = menu
        .on_close(|state: &mut State| state.file_panels.settings_menu = None)
        .build(kit, layer);
    let again = action_button(
        format!("settings-file-panel-ask-{selector}"),
        tr(lang, "もう一度確認する"),
        trf(lang, "{0} をもう一度確認する", &[&label]),
        associated.is_some(),
        t.surface2,
        t.foreground,
        move |state: &mut State, _: &mut Tx| state.remember_file_panel(selector.clone(), None),
    );
    let controls = row().center_y().gap(8.).child(menu).child(again);
    crate::view::settings::setting_row(&label, None, Some(controls), t)
}

/// A file that a plugin's panel opens too, asking which one to use.
pub(crate) fn scene(state: &mut State) {
    const PATH: &str = "docs/notes.md";
    *state = State::default();
    let element = |component: &str, style: serde_json::Value, children: serde_json::Value| {
        serde_json::json!({
            "kind": "element", "component": component, "key": null, "props": {}, "style": style,
            "accessibility_role": null, "accessibility_label": null, "events": {},
            "children": children,
        })
    };
    let text = |value: &str, size: u32| {
        let children = serde_json::json!([{"kind": "text", "text": value}]);
        element("text", serde_json::json!({"fontSize": size}), children)
    };
    let words = [
        text("リリースノート", 20),
        text("プラグインがファイルを描画しています。", 14),
    ];
    let style = serde_json::json!({"padding": 24, "gap": 12});
    let root = element("view", style, words.into_iter().collect());
    let tree = NeutralUiTree {
        panel_id: "file:notes".into(),
        instance_id: 1,
        revision: 1,
        root: serde_json::from_value(root).expect("scene tree"),
        shortcuts: Default::default(),
    };
    let panel = PluginFilePanel {
        id: "notes".into(),
        title: "リッチ Markdown".into(),
        icon: Some(PluginIcon::Named("FileText".into())),
        extensions: vec!["md".into()],
        filenames: Vec::new(),
    };
    state.open_file_tab(PATH);
    crate::scenes::load_file(
        state,
        PATH,
        "# リリースノート\n\nPaseo が描画しています。\n",
    );
    let Some(tab) = state.file_panel_mut(PATH) else {
        return;
    };
    let key = (panel.id.clone(), tab.tab_id());
    state.plugin_runtime_snapshots = vec![crate::state::PluginRuntimeSnapshot {
        plugin_id: "markdown-panel".into(),
        error: None,
        last_shutdown_cleanup_invoked: false,
        timeline: BTreeMap::new(),
        panels: Vec::new(),
        sidebar_items: Vec::new(),
        row_badges: Vec::new(),
        diagnostics: Vec::new(),
        command_center_items: Vec::new(),
        shortcuts: Default::default(),
        attachment_sources: Vec::new(),
        composer_pills: Vec::new(),
        composer: Default::default(),
        file_panels: FilePanelsSnapshot {
            panels: vec![panel],
            trees: BTreeMap::from([(key, Ok(Arc::new(tree)))]),
        },
    }];
}

#[cfg(test)]
#[path = "file_panels_tests.rs"]
mod tests;
