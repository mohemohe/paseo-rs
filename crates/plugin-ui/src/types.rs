use paseo_plugin_runtime::PluginError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc::Sender};
use std::time::Duration;

use crate::runtime::WorkerCommand;

/// Serializable icon description accepted by the local-plugin client subset.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
pub enum PluginIcon {
    Named(String),
    InlineSvg(String),
}

/// Owned workspace panel metadata. The component function itself remains
/// thread-confined inside the Boa worker and is deliberately absent here.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspacePanelContribution {
    pub id: String,
    pub title: String,
    pub icon: Option<PluginIcon>,
    pub context: String,
    pub locations: Vec<String>,
    /// How narrow the desktop Explorer may get while it shows the panel.
    pub min_width: Option<u32>,
}

/// The tab a workspace, agent or file panel is mounted in.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginPanelTab {
    /// The id the panel was registered with.
    pub panel_id: String,
    pub location: String,
    pub workspace_id: String,
    pub agent_id: Option<String>,
    /// The tab's id and the path of its file, for a file panel.
    pub file: Option<(String, String)>,
}

/// What a panel says about its tab through the `tab` prop.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum PluginTabChange {
    Modified(bool),
    /// An empty title resets it.
    Title(String),
    /// What the panel wants to find in `tab.state` when it is mounted again. `null` is a state.
    State(Option<Value>),
}

/// A panel that opens files with one of its extensions or exact names.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginFilePanel {
    pub id: String,
    pub title: String,
    /// None when the plugin draws its icon with a component.
    pub icon: Option<PluginIcon>,
    /// Without the dot, as registered; matching ignores case.
    pub extensions: Vec<String>,
    pub filenames: Vec<String>,
}

/// How the daemon addresses a file: `path` as seen from `cwd`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct PluginFileTarget {
    pub cwd: String,
    pub path: String,
}

/// The file a file panel shows.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FilePanelInput {
    /// One component instance per tab.
    pub tab_id: String,
    /// The path as the tab was opened with it.
    pub path: String,
    pub absolute_path: String,
    pub target: PluginFileTarget,
    pub line: Option<(u64, u64)>,
    /// Counts the times the tab was opened with this file.
    pub revision: u64,
    /// The tab asks whether to discard unsaved changes: writes wait until it is answered.
    #[serde(default)]
    pub hold_writes: bool,
}

/// One request of a file panel's `PluginFile`. A failure is answered with `{error}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginFileRequest {
    /// Answered with [`RpcOutput::File`], whose stat has `size`, `modifiedAt` and `revision`.
    Read { target: PluginFileTarget },
    /// Answered with the daemon's write result.
    Write {
        target: PluginFileTarget,
        content: String,
        base64: bool,
        expected_modified_at: String,
        expected_revision: Option<String>,
    },
}

/// Settings screens in the plugin detail view, in registration order.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SettingsScreenContribution {
    pub id: String,
    pub title: String,
    pub icon: Option<PluginIcon>,
}

/// Owned command-center item metadata.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandCenterItemContribution {
    pub id: String,
    pub title: String,
    pub icon: Option<PluginIcon>,
    pub context: String,
    /// The action the row runs, whose title, icon and context it shows.
    #[serde(default)]
    pub action: Option<String>,
    /// Words that find the row besides its title.
    #[serde(default)]
    pub keywords: Vec<String>,
}

/// A `/command` that runs in the app instead of going to the agent.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SlashCommandContribution {
    pub name: String,
    pub description: String,
    pub argument_hint: String,
    /// `workspace` or `agent`: where the user must be.
    pub context: String,
}

/// Something the user can do with a plugin, by its keys or a command center row.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionContribution {
    pub id: String,
    pub title: String,
    pub icon: Option<PluginIcon>,
    /// `global`, `workspace` or `agent`: where the user must be for its `run`.
    pub context: String,
    /// Without a `run`, only a mounted component's handler does something.
    pub runs: bool,
}

/// Keys that run an action, in upstream's notation (`Mod+Shift+I`, `G I`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeybindingContribution {
    pub id: String,
    pub action: String,
    pub combo: String,
    /// Applies only while a mounted component has this scope active.
    pub scope: Option<String>,
}

/// What one mounted component answers to, besides the `run` of its plugin's actions.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SurfaceShortcuts {
    /// The active scopes, outermost first.
    pub scopes: Vec<String>,
    /// The actions an enabled handler takes.
    pub handlers: Vec<String>,
    /// The component shows a dialog: these are the dialog's, and it covers other components.
    #[serde(default)]
    pub modal: bool,
}

/// Where the user is when a command runs.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandTarget {
    pub workspace_id: Option<String>,
    pub agent_id: Option<String>,
}

/// Owned metadata of a composer pill, or of a button in the workspace's header. `key` is
/// runtime-unique because the same contribution id may legitimately be registered once per
/// agent/workspace.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComposerPillContribution {
    pub key: String,
    pub id: String,
    pub workspace_id: String,
    /// Empty for a header button. See [`Self::agent`].
    pub agent_id: String,
    /// Counts the registrations of all plugins, whose buttons share one row.
    #[serde(default)]
    pub order: u64,
    pub title: String,
    pub icon: Option<PluginIcon>,
    /// The icon is a component, drawn as [`ComposerSurface::Icon`].
    #[serde(default)]
    pub component_icon: bool,
    /// Counts the updates that gave the icon, or one in the menu, another component, which is
    /// mounted afresh.
    #[serde(default)]
    pub icon_revision: u64,
    pub label: Option<String>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub disabled: bool,
    /// The last press returned a promise that has not settled.
    #[serde(default)]
    pub pending: bool,
    #[serde(default)]
    pub behavior: ComposerPillBehavior,
}

/// What pressing a composer pill, or an item of its menu, does.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ComposerPillBehavior {
    #[default]
    Action,
    Popover,
    Menu {
        items: Vec<ComposerPillMenuEntry>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ComposerPillMenuEntry {
    Separator {
        id: String,
    },
    Item {
        id: String,
        title: String,
        icon: Option<PluginIcon>,
        /// The icon is a component, drawn as [`ComposerSurface::MenuIcon`].
        #[serde(default)]
        component_icon: bool,
        hidden: bool,
        disabled: bool,
        behavior: ComposerPillBehavior,
    },
}

/// A component drawn above the composer of one visible agent.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ComposerSurface {
    /// An `addComposerPillItem` component, by item id, above the composer of `agent`.
    Item { id: String, agent: String },
    /// The content its item last passed to `openPopover`, for the focused agent.
    ItemPopover { id: String },
    /// A pill's component icon, by pill key.
    Icon { key: String },
    /// The component icon of the menu item at `path`.
    MenuIcon { key: String, path: Vec<String> },
    /// A pill's popover, or that of the menu item at `path`.
    PillPopover { key: String, path: Vec<String> },
    /// An `addComposerItem` component on the toolbar of a composer of [`PluginComposers`].
    Toolbar { id: String, composer: String },
    /// An `addNewWorkspaceItem` component. `target` names the screen and its project.
    NewWorkspace { id: String, target: String },
    /// An `addChatFooterItem` component, at the end of the agent's chat.
    ChatFooter { id: String, agent: String },
}

/// The composers a plugin reaches, as the JSON its handles are made of.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginComposers {
    /// By id: `agent:<agent id>` for a running agent, anything else for a draft.
    pub composers: BTreeMap<String, String>,
    /// The composer of the agent the user is in.
    pub focused: Option<String>,
    /// The New workspace screen, if it is shown.
    pub new_workspace: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct PluginComposerRequest {
    /// The id of a composer, or the target of a New workspace screen.
    pub composer: String,
    pub command: PluginComposerCommand,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PluginComposerCommand {
    SetPrompt {
        text: String,
    },
    InsertText {
        text: String,
    },
    Focus {
        #[serde(default)]
        selection: Option<PluginTextSelection>,
    },
    AddAttachment {
        source_id: String,
        source_title: String,
        item: Value,
    },
    RemoveAttachment {
        source_id: String,
        item_id: String,
    },
    SetProvider {
        provider: String,
    },
    SetModel {
        model: String,
    },
    SetMode {
        mode: String,
    },
    SetThinking {
        thinking: String,
    },
    /// A `null` removes its key.
    SetOptions {
        patch: BTreeMap<String, Value>,
    },
    SetMetadata {
        patch: BTreeMap<String, Value>,
    },
    SetIsolation {
        isolation: String,
    },
    SetBaseRef {
        name: String,
    },
    SetBranch {
        name: Option<String>,
    },
    SetWorkspaceMetadata {
        patch: BTreeMap<String, Value>,
    },
}

/// Offsets as JavaScript counts them, in UTF-16 units.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub struct PluginTextSelection {
    pub start: usize,
    pub end: usize,
}

/// A declarative composer pill item, mounted for each visible agent.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginComposerPillItem {
    pub id: String,
    pub title: String,
}

/// Owned picker metadata and the serializable shape used by the search RPC.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AttachmentSourceContribution {
    pub id: String,
    pub title: String,
    pub icon: Option<PluginIcon>,
    pub picker_title: String,
    pub search_placeholder: String,
    pub method: String,
    pub output: Option<crate::PluginSchemaShape>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TimelineRendererRegistration {
    pub kind: String,
    pub version: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TimelineRenderInput {
    pub agent_id: String,
    pub item_id: String,
    pub kind: String,
    pub version: u64,
    pub data: Value,
    /// Unix milliseconds, passed to the component as a JavaScript Date.
    pub timestamp_ms: i64,
    pub theme: PanelTheme,
    pub host_id: String,
    pub host_label: String,
    pub layout: PanelLayout,
    pub platform: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginScreen {
    pub id: String,
    /// None for titles computed from route parameters.
    pub title: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginSidebarHeaderItem {
    pub id: String,
    pub title: String,
}

/// A row above the footer's icon line, or an icon on it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginSidebarFooterItem {
    pub id: String,
    pub title: String,
    pub icon: bool,
}

/// The pre-0.11 `addSidebarItem`: a sidebar row the app draws itself, opening screen `surface`
/// under this item's title and icon.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginLegacySidebarItem {
    pub id: String,
    pub title: String,
    /// None when the plugin draws its icon with a component.
    pub icon: Option<PluginIcon>,
    pub surface: String,
}

/// Part of the line under a workspace's title, on every workspace of the plugin's host.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginWorkspaceRowBadgeItem {
    pub id: String,
    pub title: String,
    /// None when the plugin draws its icon with a component.
    pub icon: Option<PluginIcon>,
}

/// Current active contribution snapshot maintained by the worker.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginContributions {
    #[serde(default)]
    pub screens: Vec<PluginScreen>,
    #[serde(default)]
    pub sidebar_header_items: Vec<PluginSidebarHeaderItem>,
    #[serde(default)]
    pub sidebar_footer_items: Vec<PluginSidebarFooterItem>,
    #[serde(default)]
    pub sidebar_views: Vec<crate::PluginSidebarView>,
    #[serde(default)]
    pub legacy_sidebar_items: Vec<PluginLegacySidebarItem>,
    #[serde(default)]
    pub workspace_row_badge_items: Vec<PluginWorkspaceRowBadgeItem>,
    #[serde(default)]
    pub settings_screens: Vec<SettingsScreenContribution>,
    #[serde(default)]
    pub timeline_renderers: Vec<TimelineRendererRegistration>,
    #[serde(default)]
    pub timeline_transformers: Vec<crate::TimelineTransformerContribution>,
    #[serde(default)]
    pub themes: Vec<crate::PluginThemeContribution>,
    pub workspace_panels: Vec<WorkspacePanelContribution>,
    pub command_center_items: Vec<CommandCenterItemContribution>,
    #[serde(default)]
    pub actions: Vec<ActionContribution>,
    #[serde(default)]
    pub keybindings: Vec<KeybindingContribution>,
    #[serde(default)]
    pub slash_commands: Vec<SlashCommandContribution>,
    #[serde(default)]
    pub attachment_sources: Vec<AttachmentSourceContribution>,
    pub composer_pills: Vec<ComposerPillContribution>,
    #[serde(default)]
    pub composer_pill_items: Vec<PluginComposerPillItem>,
    /// The ids of the `addComposerItem` components.
    #[serde(default)]
    pub composer_items: Vec<String>,
    /// The ids of the `addNewWorkspaceItem` components.
    #[serde(default)]
    pub new_workspace_items: Vec<String>,
    /// The ids of the `addChatFooterItem` components.
    #[serde(default)]
    pub chat_footer_items: Vec<String>,
    /// The plugin may read any running agent's composer, not only those its items sit in.
    #[serde(default)]
    pub reads_composers: bool,
    #[serde(default)]
    pub file_panels: Vec<PluginFilePanel>,
}

/// Structured non-fatal or fatal diagnostic emitted by the compatibility runtime.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginUiDiagnostic {
    pub kind: PluginUiDiagnosticKind,
    pub phase: String,
    pub message: String,
    pub module: Option<String>,
    pub api: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PluginUiDiagnosticKind {
    Module,
    UnsupportedModule,
    ContributionValidation,
    MissingDefaultExport,
    MissingCleanup,
    Evaluation,
    Cleanup,
    Render,
    RpcSchema,
    Transport,
    Job,
    UnsupportedApi,
    Console,
}

impl PluginUiDiagnostic {
    pub fn new(
        kind: PluginUiDiagnosticKind,
        phase: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            phase: phase.into(),
            message: message.into(),
            module: None,
            api: None,
        }
    }

    pub fn from_error(kind: PluginUiDiagnosticKind, phase: &str, error: &PluginError) -> Self {
        Self::new(kind, phase, error.to_string())
    }
}

/// Neutral host component kinds supported by this compatibility layer.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub enum HostComponentKind {
    View,
    Text,
    Pressable,
    TextInput,
    Modal,
    Markdown,
    SidebarRow,
    SidebarFooterIcon,
    /// The keys of the action its `action` prop names.
    Shortcut,
    /// The local document its `url` prop has the bytes of.
    DocumentFrame,
    /// The conversation of the agent `agentId`, with the composer its `composer` prop describes
    /// or none.
    AgentChat,
    /// The page of its `html`, which the frame named `frame` exchanges messages with.
    HtmlFrame,
    ExternalLink,
    SettingsSection,
    SettingsCard,
    SettingsRow,
    SettingsSelect,
    SettingsAction,
    SettingsSwitch,
    ProviderIcon,
    /// The icon of the project `projectId` of `hostId`.
    ProjectIcon,
    Icon,
    ComposerPill,
    /// `Toggle`, `Select`, `Combobox` or `Action`, as its `control` prop says.
    ComposerControl,
    WorkspaceRowBadge,
}

/// What became of the page of an `HtmlFrame`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HtmlFrameEvent {
    /// The text the page posted.
    Message(String),
    /// The page posted more than a message may hold.
    Oversize,
    /// The view of the page is gone. The frame gets another one when it is on screen again.
    Unloaded,
}

/// The event of a view with `PanResponder` handlers. It takes `{gesture, x, y, localX, localY}`.
pub const PAN_GESTURE_EVENT: &str = "onPanGesture";

/// The events of a `Pressable` that takes part in what a press does to it. Each takes whether the
/// state began or ended.
pub const PRESSED_EVENT: &str = "onPressedChange";
pub const FOCUSED_EVENT: &str = "onFocusedChange";
pub const HOVERED_EVENT: &str = "onHoveredChange";

/// Synthetic child key carrying a `SettingsSection`'s `trailing` React node to the host renderer.
pub const SETTINGS_SECTION_TRAILING_KEY: &str = "paseo-settings-section-trailing";

/// One owned UI tree node. Event callbacks are represented only by opaque IDs;
/// no Boa object or function ever leaves the runtime worker.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum NeutralNode {
    Element {
        component: HostComponentKind,
        key: Option<String>,
        props: BTreeMap<String, Value>,
        style: BTreeMap<String, Value>,
        accessibility_role: Option<String>,
        accessibility_label: Option<String>,
        events: BTreeMap<String, u64>,
        children: Vec<NeutralNode>,
    },
    Text {
        text: String,
    },
    Empty,
}

/// A rendered panel tree plus the revision required when dispatching events.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct NeutralUiTree {
    pub panel_id: String,
    pub instance_id: u64,
    pub revision: u64,
    pub root: NeutralNode,
    #[serde(default)]
    pub shortcuts: SurfaceShortcuts,
}

/// Serializable render input supplied by the host adapter.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PanelRenderInput {
    #[serde(default)]
    pub host_id: String,
    #[serde(default)]
    pub host_label: String,
    pub location: String,
    pub workspace_id: String,
    pub workspace_name: String,
    #[serde(default)]
    pub agent_id: Option<String>,
    /// For a sidebar view, whose workspace and agent the window shows; `host_id` is the plugin's.
    #[serde(default)]
    pub shown_host_id: String,
    pub theme: PanelTheme,
    pub layout: PanelLayout,
    /// Supply only the route belonging to this server and plugin installation.
    #[serde(default)]
    pub current_screen: Option<(String, BTreeMap<String, String>)>,
    pub browser_available: bool,
    /// Set for a file panel only.
    #[serde(default)]
    pub file: Option<FilePanelInput>,
    /// What the panel last gave its tab's `setState`. Read when the panel is mounted.
    #[serde(default)]
    pub tab_state: Option<Value>,
}

impl PanelRenderInput {
    pub fn new(workspace_id: impl Into<String>, workspace_name: impl Into<String>) -> Self {
        let workspace_id = workspace_id.into();
        Self {
            host_id: String::new(),
            host_label: String::new(),
            workspace_id,
            location: "workspace".into(),
            workspace_name: workspace_name.into(),
            agent_id: None,
            shown_host_id: String::new(),
            theme: PanelTheme::default(),
            layout: PanelLayout::default(),
            current_screen: None,
            browser_available: true,
            file: None,
            tab_state: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct PanelTheme {
    pub font_size: BTreeMap<String, u32>,
    pub colors: BTreeMap<String, String>,
}

impl Default for PanelTheme {
    fn default() -> Self {
        Self {
            font_size: [
                ("sm", 12),
                ("base", 14),
                ("lg", 16),
                ("xl", 18),
                ("2xl", 20),
                ("3xl", 22),
                ("4xl", 26),
                ("content", 15),
                ("code", 12),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
            colors: BTreeMap::from([
                ("surface1".to_owned(), "#192028".to_owned()),
                ("surface2".to_owned(), "#232c36".to_owned()),
                ("border".to_owned(), "#36414d".to_owned()),
                ("statusSuccess".to_owned(), "#66cb9f".to_owned()),
                ("statusWarning".to_owned(), "#c09664".to_owned()),
                ("surface0".to_owned(), "#101418".to_owned()),
                ("foreground".to_owned(), "#f3f6f8".to_owned()),
                ("foregroundMuted".to_owned(), "#9aa7b2".to_owned()),
                ("accent".to_owned(), "#4f8cff".to_owned()),
                ("accentForeground".to_owned(), "#ffffff".to_owned()),
                ("statusDanger".to_owned(), "#ff657a".to_owned()),
            ]),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PanelLayout {
    pub compact: bool,
}

/// Owned events produced by the worker for a later Rune or desktop adapter.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PluginUiEvent {
    ContributionsChanged {
        contributions: Box<PluginContributions>,
    },
    /// Only composer pills changed: a pill's label may tick several times a second, so this
    /// does not ask for the other surfaces to render again.
    ComposerPillsChanged,
    /// A component reads the host's terminals, or none does anymore.
    TerminalsObserved(bool),
    /// The sidebar item mounted as `instance_id` opened a popover, or it, or the popover itself,
    /// closed it.
    SidebarPopover {
        instance_id: u64,
        open: bool,
    },
    /// A plugin opened or closed the popover `surface` for one agent's composer.
    ComposerPopover {
        surface: ComposerSurface,
        workspace_id: String,
        agent_id: String,
        open: bool,
    },
    /// A composer pill's press or a slash command threw or rejected.
    ComposerPillFailed {
        message: String,
    },
    PanelRendered {
        tree: NeutralUiTree,
    },
    /// A message, as JSON, for the page of an `HtmlFrame`.
    HtmlFramePost {
        frame: String,
        text: String,
    },
    TabChanged {
        tab: PluginPanelTab,
        change: PluginTabChange,
    },
    OpenScreenRequested {
        screen_id: String,
        params: BTreeMap<String, String>,
    },
    /// `openSettings(screenId)`: open this plugin's settings page on a registered
    /// settings screen (upstream `navigation.openSettings`), not an `addScreen` route.
    OpenSettingsRequested {
        screen_id: String,
    },
    OpenExternalUrlRequested {
        url: String,
    },
    OpenPanelRequested {
        agent_id: Option<String>,
        location: Option<String>,
        panel_id: String,
        workspace_id: Option<String>,
    },
    /// `navigation.openAgent`; no server means the plugin's own host.
    OpenAgentRequested {
        agent_id: String,
        server_id: Option<String>,
        /// Show only that host in the sidebar.
        focus_host: bool,
    },
    /// `navigation.openWorkspace`; no server means the plugin's own host.
    OpenWorkspaceRequested {
        workspace_id: String,
        server_id: Option<String>,
        focus_host: bool,
    },
    /// A sidebar view's `navigation.openTerminal`.
    OpenTerminalRequested {
        terminal_id: String,
        workspace_id: String,
        server_id: Option<String>,
    },
    /// A sidebar view's `navigation.openProject`: the form for a new workspace in it.
    OpenProjectRequested {
        project_id: String,
        server_id: Option<String>,
    },
    /// A sidebar view wanted to open an `agent`, `terminal` or `project` that is gone.
    OpenUnavailable {
        entity: String,
    },
    /// `client.sidebarView` chose `<plugin>/<view>`, or the default workspace list.
    SidebarViewSelected {
        selection: Option<String>,
    },
    /// A mounted sidebar view failed to render again.
    SidebarViewFailed {
        instance_id: u64,
        message: String,
    },
    /// The handlers of an opened notification have run; `handled` when one succeeded.
    NotificationOpened {
        notification_id: String,
        handled: bool,
    },
    OpenBrowserRequested {
        url: String,
        workspace_id: String,
        server_id: Option<String>,
    },
    Diagnostic {
        diagnostic: PluginUiDiagnostic,
    },
    Console {
        stream: ConsoleStream,
        message: String,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ConsoleStream {
    Stdout,
    Stderr,
}

/// The directory the entity hooks read: upstream's `PluginWorkspaceSnapshot` and its siblings,
/// each as JSON text. Refs are written `[kind, hostId, id]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginEntities {
    /// The plugin's own host, whose entities the string ids of older plugins name.
    pub host: String,
    pub workspaces: Vec<String>,
    pub agents: Vec<String>,
    pub projects: Vec<String>,
    /// Every terminal of the hosts, and why a host cannot list them. Read only once a plugin
    /// asked, see [`PluginUiEvent::TerminalsObserved`].
    pub terminals: Vec<String>,
    pub terminal_errors: BTreeMap<String, String>,
    /// The hosts the user configured, that of the app first; none until they are known.
    pub hosts: Vec<PluginHostSummary>,
}

/// Upstream `PluginHostSummary`, a host of `useHosts`.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginHostSummary {
    pub server_id: String,
    pub label: String,
    /// "connecting", "online", "offline" or "error".
    pub status: &'static str,
}

/// Owned host-side error for asynchronous client services.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostCallError {
    pub message: String,
}

impl HostCallError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for HostCallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for HostCallError {}

/// Exactly-once completion handle passed to an asynchronous host service.
pub struct HostCompletion<T> {
    callback: Arc<dyn Fn(T) + Send + Sync>,
    sent: Arc<AtomicBool>,
}

impl<T> Clone for HostCompletion<T> {
    fn clone(&self) -> Self {
        Self {
            callback: self.callback.clone(),
            sent: self.sent.clone(),
        }
    }
}

impl<T> HostCompletion<T> {
    pub fn new(callback: impl Fn(T) + Send + Sync + 'static) -> Self {
        Self {
            callback: Arc::new(callback),
            sent: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn complete(self, value: T) {
        if !self.sent.swap(true, Ordering::SeqCst) {
            (self.callback)(value);
        }
    }
}

/// Owned RPC payload. Missing JSON represents JavaScript undefined.
#[derive(Debug, PartialEq)]
pub enum RpcOutput {
    Json(Option<Value>),
    Binary(Vec<u8>),
    /// A file's contents: the object `stat` with the bytes as `bytes`.
    File {
        bytes: Vec<u8>,
        stat: Value,
    },
}

#[derive(Debug, PartialEq)]
pub enum RpcSubscriptionEvent {
    Ready,
    Event(RpcOutput),
    Closed(Option<String>),
}

// Allow a full-sized plugin frame, but bound both large payloads and tiny event floods.
pub(crate) const MAX_QUEUED_RPC_EVENTS: usize = 64;
const MAX_QUEUED_RPC_BYTES: usize = 100 * 1024 * 1024;

fn json_event_bytes(value: &Value) -> usize {
    size_of::<Value>()
        + match value {
            Value::String(text) => text.len(),
            Value::Array(items) => items.iter().map(json_event_bytes).sum(),
            Value::Object(fields) => fields
                .iter()
                .map(|(key, value)| size_of::<String>() + key.len() + json_event_bytes(value))
                .sum(),
            _ => 0,
        }
}

#[derive(Default)]
struct RpcEventQueue {
    events: VecDeque<(RpcSubscriptionEvent, usize)>,
    bytes: usize,
    closed: bool,
    overflow: bool,
}

#[derive(Clone)]
pub struct RpcEventSink {
    operation_id: u64,
    commands: Sender<WorkerCommand>,
    queue: Arc<Mutex<RpcEventQueue>>,
}

impl RpcEventSink {
    pub(crate) fn new(operation_id: u64, commands: Sender<WorkerCommand>) -> Self {
        Self {
            operation_id,
            commands,
            queue: Arc::default(),
        }
    }

    pub fn send(&self, event: RpcSubscriptionEvent) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if queue.closed {
            return;
        }
        let bytes = match &event {
            RpcSubscriptionEvent::Event(RpcOutput::Binary(data)) => data.len(),
            RpcSubscriptionEvent::Event(RpcOutput::Json(Some(value))) => json_event_bytes(value),
            RpcSubscriptionEvent::Closed(Some(message)) => message.len(),
            _ => 0,
        };
        if queue.events.len() >= MAX_QUEUED_RPC_EVENTS || bytes > MAX_QUEUED_RPC_BYTES - queue.bytes
        {
            // Discard the backlog so teardown never waits for a full queue of JS callbacks.
            queue.events.clear();
            queue.closed = true;
            queue.overflow = true;
        } else {
            queue.closed = matches!(event, RpcSubscriptionEvent::Closed(_));
            queue.bytes += bytes;
            queue.events.push_back((event, bytes));
        }
        // One lightweight wake per accepted event preserves FIFO ordering relative to
        // render commands. Control messages never compete for event capacity.
        if self
            .commands
            .send(WorkerCommand::SubscriptionEvent {
                operation_id: self.operation_id,
                sink: self.clone(),
            })
            .is_err()
        {
            queue.events.clear();
            queue.closed = true;
        }
    }

    pub(crate) fn dequeue(&self) -> Option<Result<RpcSubscriptionEvent, &'static str>> {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if std::mem::take(&mut queue.overflow) {
            return Some(Err("RPC subscription event queue overflow"));
        }
        let (event, bytes) = queue.events.pop_front()?;
        queue.bytes -= bytes;
        Some(Ok(event))
    }
}

/// RPC invocation requested by plugin JavaScript.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RpcInvocation {
    pub operation_id: u64,
    pub method: String,
    /// None is omitted, Some(Value::Null) is explicit null.
    #[serde(
        default,
        deserialize_with = "deserialize_rpc_input",
        skip_serializing_if = "Option::is_none"
    )]
    pub input: Option<Value>,
}

fn deserialize_rpc_input<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

/// A session message the `paseo` SDK of a plugin sends to the host.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginSessionRequest {
    /// The message, without a `requestId` unless the plugin chose one.
    pub message: Value,
    /// How long to wait for the answer; without one until the connection is lost.
    pub timeout: Option<Duration>,
    /// The connection of [`PluginClientHost::session_connect`] it goes over, rather than the
    /// one to the displayed host.
    pub connection: Option<u64>,
}

impl PluginSessionRequest {
    /// The type of the message.
    pub fn kind(&self) -> &str {
        self.message["type"].as_str().unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToastVariant {
    #[default]
    Default,
    Info,
    Success,
    Warning,
    Error,
}

/// A message over the app.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginToast {
    pub message: String,
    pub variant: ToastVariant,
    pub seconds: f64,
}

/// Host services needed by the local-plugin compatibility subset. Methods are
/// called on the Boa worker thread, but implementations must complete through
/// the supplied owned handles and may use their own threads.
pub trait PluginClientHost: Send + Sync + 'static {
    /// The language tag plugin text is presented in. Read when the runtime starts.
    fn locale(&self) -> String {
        "en".into()
    }

    /// Let a host with a workspace directory reject navigation synchronously in JS.
    fn validate_browser_request(
        &self,
        _url: &str,
        _workspace_id: &str,
        _server_id: Option<&str>,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Device records are shared by plugin ID and definition ID across servers.
    fn read_device_settings(&self, _id: &str) -> Result<Option<Value>, String> {
        Ok(None)
    }

    fn write_device_settings(&self, _id: &str, _value: Value) -> Result<(), String> {
        Err("Device settings storage is unavailable".into())
    }

    /// Shows the message for a while, for `useToast` in the plugin UI kit.
    fn show_toast(&self, _toast: PluginToast) {}

    /// Copies plain text to the client clipboard for `copyText` in the plugin UI kit.
    fn copy_text(&self, _text: &str) -> Result<(), String> {
        Ok(())
    }

    fn invoke_rpc(
        &self,
        invocation: RpcInvocation,
        completion: HostCompletion<Result<Value, HostCallError>>,
    );

    /// Existing JSON-only hosts can continue implementing invoke_rpc.
    fn invoke_rpc_output(
        &self,
        invocation: RpcInvocation,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    ) {
        self.invoke_rpc(
            invocation,
            HostCompletion::new(move |result: Result<Value, HostCallError>| {
                completion
                    .clone()
                    .complete(result.map(|value| RpcOutput::Json(Some(value))));
            }),
        );
    }

    fn subscribe_rpc(&self, _invocation: RpcInvocation, events: RpcEventSink) {
        events.send(RpcSubscriptionEvent::Closed(Some(
            "RPC subscriptions are unavailable".into(),
        )));
    }

    /// Read one timeline page: `options` are the SDK's `timeline.refetch` options.
    fn fetch_agent_timeline(
        &self,
        _operation_id: u64,
        _connection: Option<u64>,
        _agent_id: &str,
        _options: Value,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    ) {
        completion.complete(Err(HostCallError::new("Agent timelines are unavailable")));
    }

    /// Stream one agent's live timeline events until [`Self::cancel_rpc`].
    fn subscribe_agent_timeline(
        &self,
        _operation_id: u64,
        _connection: Option<u64>,
        _agent_id: &str,
        events: RpcEventSink,
    ) {
        events.send(RpcSubscriptionEvent::Closed(Some(
            "Agent timelines are unavailable".into(),
        )));
    }

    fn file_request(
        &self,
        _request: PluginFileRequest,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    ) {
        completion.complete(Err(HostCallError::new("Files are unavailable")));
    }

    /// Changes a composer or the New workspace screen for the plugin.
    fn composer_request(
        &self,
        _request: PluginComposerRequest,
        completion: HostCompletion<Result<(), HostCallError>>,
    ) {
        completion.complete(Err(HostCallError::new("Composers are unavailable")));
    }

    /// Stream the daemon's versions of one file, the current one first, until
    /// [`Self::cancel_rpc`].
    fn watch_file(&self, _operation_id: u64, _target: PluginFileTarget, events: RpcEventSink) {
        events.send(RpcSubscriptionEvent::Closed(Some(
            "Files are unavailable".into(),
        )));
    }

    /// For subscriptions, send Closed on the original sink when cancellation
    /// finishes, including any release error so handle.release() can reject.
    fn cancel_rpc(&self, _operation_id: u64) {}

    /// The id of the host the session talks to.
    fn server_id(&self) -> Option<String> {
        None
    }

    /// The directory when the plugin starts; later ones come with `set_entities`.
    fn entities(&self) -> std::sync::Arc<PluginEntities> {
        std::sync::Arc::default()
    }

    /// Opens a connection to another host, named by `operation_id` until [`Self::cancel_rpc`].
    /// Its one event is `{}`, or `{error}` as in [`Self::session_request`].
    fn session_connect(&self, _operation_id: u64, _server_id: &str, events: RpcEventSink) {
        events.send(RpcSubscriptionEvent::Closed(Some(
            "The daemon is unavailable".into(),
        )));
    }

    /// Completes with `{info}`, the `serverId` and `features` of the host, or with `{error}`.
    fn session_info(
        &self,
        _connection: Option<u64>,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    ) {
        completion.complete(Err(HostCallError::new("The daemon is unavailable")));
    }

    /// Sends a message and completes with `{payload}` of its answer, or with `{error}`:
    /// `{message}`, and `requestId`, `requestType` and `code` when the daemon refused it.
    fn session_request(
        &self,
        _operation_id: u64,
        _request: PluginSessionRequest,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    ) {
        completion.complete(Err(HostCallError::new("The daemon is unavailable")));
    }

    /// Sends a message that has no answer.
    fn session_send(
        &self,
        _request: PluginSessionRequest,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    ) {
        completion.complete(Err(HostCallError::new("The daemon is unavailable")));
    }

    /// Sends a message and streams what follows until [`Self::cancel_rpc`]: `{snapshot}` with
    /// the payload of the answer, again after each reconnect, `{update}` with each message for
    /// its subscription, or `{error}` as in [`Self::session_request`], which ends it.
    fn session_subscribe(
        &self,
        _operation_id: u64,
        _request: PluginSessionRequest,
        events: RpcEventSink,
    ) {
        events.send(RpcSubscriptionEvent::Closed(Some(
            "The daemon is unavailable".into(),
        )));
    }
}

/// Shared owner-visible state updated only with owned values.
#[derive(Default)]
pub(crate) struct SharedPluginState {
    pub contributions: PluginContributions,
    pub diagnostics: Vec<PluginUiDiagnostic>,
    pub events: VecDeque<PluginUiEvent>,
}

pub(crate) type SharedStateHandle = Arc<Mutex<SharedPluginState>>;

pub(crate) fn lock_shared(
    shared: &SharedStateHandle,
) -> std::sync::MutexGuard<'_, SharedPluginState> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn emit_event(shared: &SharedStateHandle, event: PluginUiEvent) {
    lock_shared(shared).events.push_back(event);
}

pub(crate) fn emit_diagnostic(shared: &SharedStateHandle, diagnostic: PluginUiDiagnostic) {
    let mut shared = lock_shared(shared);
    shared.diagnostics.push(diagnostic.clone());
    shared
        .events
        .push_back(PluginUiEvent::Diagnostic { diagnostic });
}

/// Publish composer pills alone. Nothing is sent when a tick left them unchanged.
pub(crate) fn replace_composer_pills(
    shared: &SharedStateHandle,
    pills: Vec<ComposerPillContribution>,
) {
    let mut shared = lock_shared(shared);
    if shared.contributions.composer_pills == pills {
        return;
    }
    shared.contributions.composer_pills = pills;
    if shared.events.back() != Some(&PluginUiEvent::ComposerPillsChanged) {
        shared.events.push_back(PluginUiEvent::ComposerPillsChanged);
    }
}

pub(crate) fn replace_contributions(
    shared: &SharedStateHandle,
    contributions: PluginContributions,
) {
    let mut shared = lock_shared(shared);
    shared.contributions = contributions.clone();
    shared
        .events
        .push_back(PluginUiEvent::ContributionsChanged {
            contributions: Box::new(contributions),
        });
}
