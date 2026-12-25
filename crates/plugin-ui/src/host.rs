use crate::PluginSchemaShape;
use crate::runtime::WorkerCommand;
use crate::translations::{client_i18n, define_translations, message_text, use_translation};
use crate::types::{
    AttachmentSourceContribution, CommandCenterItemContribution, ComposerPillBehavior,
    ComposerPillContribution, ComposerPillMenuEntry, ComposerSurface, ConsoleStream,
    HostCompletion, PanelRenderInput, PluginClientHost, PluginContributions, PluginIcon,
    PluginToast, PluginUiEvent, RpcEventSink, RpcInvocation, RpcSubscriptionEvent,
    SettingsScreenContribution, SharedStateHandle, TimelineRenderInput,
    TimelineRendererRegistration, ToastVariant, WorkspacePanelContribution, emit_event,
    replace_composer_pills, replace_contributions,
};
use boa_engine::builtins::map::ordered_map::OrderedMap;
use boa_engine::builtins::promise::ResolvingFunctions;
use boa_engine::builtins::proxy::Proxy;
use boa_engine::module::{Module, SyntheticModule, SyntheticModuleInitializer};
use boa_engine::object::builtins::{JsArray, JsFunction, JsPromise, JsUint8Array};
use boa_engine::object::{FunctionObjectBuilder, JsObject, ObjectInitializer};
use boa_engine::property::{Attribute, PropertyKey};
use boa_engine::{
    Context, Finalize, JsData, JsError, JsNativeError, JsResult, JsString, JsSymbol, JsValue,
    NativeFunction, Trace, js_string,
};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;

static NEXT_EVENT_HANDLER_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_BUTTON_ORDER: AtomicU64 = AtomicU64::new(1);
static NEXT_OPERATION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_RUNTIME_GENERATION: AtomicU64 = AtomicU64::new(1);

pub(crate) const HOST_PLUGIN: &str = "@getpaseo/plugin";
pub(crate) const HOST_PLUGIN_CLIENT: &str = "@getpaseo/plugin/client";
pub(crate) const HOST_PLUGIN_CLIENT_UI: &str = "@getpaseo/plugin/client/ui";
pub(crate) const HOST_PLUGIN_CLIENT_REACT_NATIVE: &str = "@getpaseo/plugin/client/react-native";
pub(crate) const HOST_REACT: &str = "react";
pub(crate) const HOST_REACT_JSX_RUNTIME: &str = "react/jsx-runtime";
pub(crate) const HOST_PASEO_JSX_RUNTIME: &str = "@paseo/plugin-jsx/jsx-runtime";
pub(crate) const HOST_REACT_NATIVE: &str = "react-native";
pub(crate) const HOST_REACT_QUERY: &str = "@tanstack/react-query";
pub(crate) const HOST_ZOD: &str = "zod";

#[derive(Clone, Trace, Finalize, JsData)]
struct ZodSchemaData {
    kind: ZodSchemaKind,
}

#[derive(Clone, Trace, Finalize)]
enum ZodSchemaKind {
    Default(
        JsObject,
        JsValue,
        #[unsafe_ignore_trace] Option<serde_json::Value>,
    ),
    Optional(JsObject),
    Nullable(JsObject),
    Boolean,
    Integer,
    Null,
    Number,
    String,
    #[allow(dead_code)]
    Url,
    Array(JsObject),
    Unknown,
    Void,
    Uint8Array,
    Union(Vec<JsObject>),
    Object(BTreeMap<String, JsObject>),
    StrictObject(BTreeMap<String, JsObject>),
    PassthroughObject(BTreeMap<String, JsObject>),
    Enum(Vec<String>),
    Literal(#[unsafe_ignore_trace] serde_json::Value),
    Described(JsObject, String),
    Bounded(
        JsObject,
        #[unsafe_ignore_trace] Option<serde_json::Number>,
        #[unsafe_ignore_trace] Option<serde_json::Number>,
    ),
    Catch(
        JsObject,
        JsValue,
        #[unsafe_ignore_trace] Option<serde_json::Value>,
    ),
    Record(JsObject, JsObject),
    Tuple(Vec<JsObject>),
    Coerce(JsObject),
    Trimmed(JsObject),
    Lowercase(JsObject),
    Uppercase(JsObject),
    StringFormat(
        JsObject,
        #[unsafe_ignore_trace] paseo_plugin_runtime::StringFormat,
    ),
    Positive(JsObject),
    Nonnegative(JsObject),
    Negative(JsObject),
    Finite(JsObject),
    MultipleOf(JsObject, #[unsafe_ignore_trace] serde_json::Number),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Trace, Finalize)]
#[boa_gc(empty_trace)]
pub(crate) enum RegistrationKind {
    TimelineRenderer,
    TimelineTransformer,
    WorkspacePanel,
    Screen,
    SidebarHeaderItem,
    SidebarFooterItem,
    SidebarFooterIcon,
    SidebarView,
    LegacySidebarItem,
    WorkspaceRowBadgeItem,
    SettingsScreen,
    CommandCenterItem,
    SlashCommand,
    AttachmentSource,
    ComposerPill,
    ComposerPillItem,
    ComposerItem,
    NewWorkspaceItem,
    ChatFooterItem,
    FilePanel,
    Theme,
    NotificationOpenHandler,
    Action,
    Keybinding,
    Generic,
}

impl RegistrationKind {
    /// What upstream calls it in the errors about its id.
    fn name(self) -> &'static str {
        match self {
            Self::TimelineRenderer => "timeline renderer",
            Self::TimelineTransformer => "timeline transformer",
            Self::WorkspacePanel => "workspace panel",
            Self::Screen => "screen",
            Self::SidebarHeaderItem | Self::LegacySidebarItem => "sidebar header item",
            Self::SidebarFooterItem | Self::SidebarFooterIcon => "sidebar footer item",
            Self::SidebarView => "sidebar view",
            Self::WorkspaceRowBadgeItem => "workspace row badge item",
            Self::SettingsScreen => "settings screen",
            Self::CommandCenterItem => "Command Center item",
            Self::SlashCommand => "client slash command",
            Self::AttachmentSource => "attachment source",
            Self::ComposerPill => "plugin button",
            Self::ComposerPillItem => "composer pill item",
            Self::ComposerItem => "composer item",
            Self::NewWorkspaceItem => "New workspace item",
            Self::ChatFooterItem => "chat footer item",
            Self::FilePanel => "file panel",
            Self::Theme => "theme",
            Self::NotificationOpenHandler => "notification open handler",
            Self::Action => "action",
            Self::Keybinding => "keybinding",
            Self::Generic => "contribution",
        }
    }

    /// `name` as upstream starts the other errors with it.
    pub(crate) fn subject(self, id: &str) -> String {
        let name = match self {
            Self::SidebarHeaderItem
            | Self::LegacySidebarItem
            | Self::SidebarFooterItem
            | Self::SidebarFooterIcon => "sidebar item",
            kind => kind.name(),
        };
        let (first, rest) = name.split_at(1);
        format!("{}{rest} {id}", first.to_uppercase())
    }

    /// Upstream `requireId`.
    pub(crate) fn id(self, source: &JsObject, context: &mut Context) -> JsResult<String> {
        contribution_id(source, "id", &format!("{} id", self.name()), context)
    }

    pub(crate) fn title(
        self,
        id: &str,
        source: &JsObject,
        context: &mut Context,
    ) -> JsResult<String> {
        let title = source.get(js_string!("title"), context)?;
        plugin_text(&title, context)?
            .ok_or_else(|| plugin_error(format!("{} has no title", self.subject(id))))
    }

    /// Fails like upstream `parsePluginIcon` for an icon that is missing.
    pub(crate) fn needs_icon(
        self,
        id: &str,
        source: &JsObject,
        context: &mut Context,
    ) -> JsResult<()> {
        let icon = source.get(js_string!("icon"), context)?;
        if icon.is_null_or_undefined() {
            return Err(plugin_error(format!("{} has no icon", self.subject(id))));
        }
        Ok(())
    }

    pub(crate) fn not_a_component(self, id: &str) -> JsError {
        plugin_error(format!("{} is not a component", self.subject(id)))
    }
}

pub(crate) fn contribution_id(
    source: &JsObject,
    field: &str,
    label: &str,
    context: &mut Context,
) -> JsResult<String> {
    let value = source.get(JsString::from(field), context)?;
    let id = value.as_string().map(|id| id.to_std_string_escaped());
    let id = id.unwrap_or_default().trim().to_owned();
    if valid_contribution_id(&id) {
        return Ok(id);
    }
    let value = match value.as_string() {
        Some(value) => value.to_std_string_escaped(),
        None => value.display().to_string(),
    };
    Err(plugin_error(format!("Invalid {label}: {value}")))
}

pub(crate) struct Registration {
    pub kind: RegistrationKind,
    pub source: JsObject,
}

pub(crate) struct ComponentRegistration<M> {
    pub registration_id: u64,
    pub metadata: M,
    pub component: JsFunction,
}

pub(crate) struct SlashCommandRegistration {
    pub metadata: crate::SlashCommandContribution,
    pub on_submit: JsFunction,
}

pub(crate) struct CommandCenterRegistration {
    pub registration_id: u64,
    pub metadata: CommandCenterItemContribution,
    pub on_select: Option<JsFunction>,
}

pub(crate) struct ComposerPillRegistration {
    pub registration_id: u64,
    pub metadata: ComposerPillContribution,
    pub icon: Option<JsFunction>,
    pub behavior: PillBehavior,
}

/// The JavaScript half of a [`ComposerPillBehavior`].
#[derive(Clone)]
pub(crate) enum PillBehavior {
    Action(JsFunction),
    Popover(JsFunction),
    Menu(Vec<PillMenuItem>),
}

#[derive(Clone)]
pub(crate) struct PillMenuItem {
    id: String,
    pub icon: Option<JsFunction>,
    behavior: PillBehavior,
}

impl PillBehavior {
    /// The behavior of the menu item at `path`; an empty path is this behavior.
    pub fn at(&self, path: &[String]) -> Option<&PillBehavior> {
        if path.is_empty() {
            Some(self)
        } else {
            Some(&self.item(path)?.behavior)
        }
    }

    pub fn item(&self, path: &[String]) -> Option<&PillMenuItem> {
        let (id, rest) = path.split_first()?;
        let Self::Menu(items) = self else {
            return None;
        };
        let item = items.iter().find(|item| item.id == *id)?;
        if rest.is_empty() {
            Some(item)
        } else {
            item.behavior.item(rest)
        }
    }

    /// The component icons of a menu and of those below it.
    fn icons(&self) -> Vec<&JsFunction> {
        let Self::Menu(items) = self else {
            return Vec::new();
        };
        let items = items.iter();
        items
            .flat_map(|item| item.icon.iter().chain(item.behavior.icons()))
            .collect()
    }
}

impl ComposerPillContribution {
    /// The agent whose composer shows it; none for a button of the workspace's header.
    pub fn agent(&self) -> Option<&str> {
        (!self.agent_id.is_empty()).then_some(self.agent_id.as_str())
    }

    /// Whether the menu item at `path` can be chosen; an empty path is the pill itself.
    pub(crate) fn accepts_press(&self, path: &[String]) -> bool {
        if self.hidden || self.disabled || self.pending {
            return false;
        }
        let mut behavior = &self.behavior;
        for step in path {
            let ComposerPillBehavior::Menu { items } = behavior else {
                return false;
            };
            let Some(next) = items.iter().find_map(|entry| match entry {
                ComposerPillMenuEntry::Item {
                    id,
                    hidden: false,
                    disabled: false,
                    behavior,
                    ..
                } if id == step => Some(behavior),
                _ => None,
            }) else {
                return false;
            };
            behavior = next;
        }
        true
    }
}

pub(crate) enum PendingOperation {
    Rpc {
        resolvers: ResolvingFunctions,
        output: PluginSchemaShape,
        method: String,
    },
    Subscription(SubscriptionOperation),
    Releasing(Option<(JsPromise, ResolvingFunctions)>),
}

impl PendingOperation {
    fn abort_signal(&self) -> Option<u64> {
        match self {
            Self::Rpc { .. } | Self::Releasing(_) => None,
            Self::Subscription(operation) => operation.abort_signal,
        }
    }
}

#[derive(Clone)]
pub(crate) struct MutationSlot {
    pub data: JsValue,
    pub error: JsValue,
    pub variables: JsValue,
    pub context: JsValue,
    pub has_data: bool,
    pub has_error: bool,
    pub is_pending: bool,
    pub generation: u64,
    pub mutation_fn: JsFunction,
    pub on_mutate: Option<JsFunction>,
    pub on_success: Option<JsFunction>,
    pub on_error: Option<JsFunction>,
    pub on_settled: Option<JsFunction>,
    pub call_on_success: Option<JsFunction>,
    pub call_on_error: Option<JsFunction>,
    pub call_on_settled: Option<JsFunction>,
    pub resolve: Option<JsFunction>,
    pub reject: Option<JsFunction>,
    pub mutate: JsFunction,
    pub mutate_async: JsFunction,
    pub reset: JsFunction,
}

#[derive(Clone)]
pub(crate) enum HookSlot {
    State {
        value: JsValue,
        setter: JsFunction,
    },
    Reducer {
        value: JsValue,
        dispatch: JsFunction,
    },
    Memo {
        value: JsValue,
        deps: Vec<JsValue>,
    },
    Callback {
        value: JsValue,
        deps: Vec<JsValue>,
    },
    Ref {
        value: JsObject,
    },
    Effect {
        deps: Vec<JsValue>,
        create: JsFunction,
        cleanup: Option<JsFunction>,
        #[allow(dead_code)]
        layout: bool,
        pending: bool,
    },
    /// What an entity hook such as `useWorkspace` last returned.
    Entity {
        value: JsValue,
    },
    Mutation(MutationSlot),
    Subscription(SubscriptionSlot),
    Settings {
        id: String,
        state: JsObject,
    },
}

pub(crate) struct TimelineRenderer {
    pub registration_id: u64,
    pub metadata: TimelineRendererRegistration,
    pub schema: JsObject,
    pub component: JsFunction,
}

pub(crate) struct ComponentInstance {
    pub timeline: Option<(Arc<TimelineRenderInput>, JsObject)>,
    pub composer: Option<ComposerSurface>,
    pub id: u64,
    pub registration_id: u64,
    pub panel_id: String,
    pub component: JsFunction,
    pub input: PanelRenderInput,
    pub revision: u64,
    pub retained_handlers: BTreeSet<u64>,
    pub event_handlers: BTreeMap<u64, JsFunction>,
    pub last_tree: Option<crate::types::NeutralUiTree>,
    pub shortcuts: crate::shortcuts::MountedShortcuts,
}

pub(crate) struct RenderingState {
    pub instance_id: u64,
    pub scope: String,
    pub hook_cursor: usize,
    pub used_hooks: BTreeMap<String, usize>,
    pub input: PanelRenderInput,
    pub context_stack: Vec<(u64, JsValue)>,
    pub shortcuts: crate::shortcuts::MountedShortcuts,
    /// The paths of the `Pressable`s in some state.
    pub pressables: BTreeSet<String>,
}

/// Rust-only host state stored in Boa's HostDefined slot. It is accessed only
/// on the dedicated Boa worker thread.
pub(crate) struct PluginClientHostState {
    pub host: Arc<dyn PluginClientHost>,
    pub locale: String,
    pub commands: Sender<WorkerCommand>,
    pub shared: SharedStateHandle,
    pub shallow_equal: JsFunction,
    pub active: bool,
    pub runtime_generation: u64,
    pub cleanup: Option<JsFunction>,
    pub cleanup_invoked: bool,
    pub warned_invalid_sidebar_icon: bool,
    pub warned_invalid_provider_icon: bool,
    pub registrations: BTreeMap<u64, Registration>,
    pub timeline_renderers: BTreeMap<String, TimelineRenderer>,
    pub workspace_panels: BTreeMap<String, ComponentRegistration<WorkspacePanelContribution>>,
    pub screens: BTreeMap<u64, ComponentRegistration<crate::PluginScreen>>,
    pub sidebar_header_items: BTreeMap<u64, ComponentRegistration<crate::PluginSidebarHeaderItem>>,
    pub sidebar_footer_items: BTreeMap<u64, ComponentRegistration<crate::PluginSidebarFooterItem>>,
    pub sidebar_views: BTreeMap<u64, ComponentRegistration<crate::PluginSidebarView>>,
    pub legacy_sidebar_items: BTreeMap<u64, crate::PluginLegacySidebarItem>,
    pub workspace_row_badge_items:
        BTreeMap<u64, ComponentRegistration<crate::PluginWorkspaceRowBadgeItem>>,
    pub settings_screens: BTreeMap<u64, ComponentRegistration<SettingsScreenContribution>>,
    pub command_center_items: BTreeMap<String, CommandCenterRegistration>,
    pub actions: BTreeMap<u64, crate::shortcuts::ActionRegistration>,
    /// Actions of a context this version does not know, whose bindings are left out as well.
    pub skipped_actions: BTreeMap<u64, String>,
    pub keybindings: BTreeMap<u64, crate::KeybindingContribution>,
    pub slash_commands: BTreeMap<u64, SlashCommandRegistration>,
    pub timeline_transformers: BTreeMap<u64, crate::timeline_transform::TimelineTransformer>,
    pub timeline_projector: Option<JsObject>,
    pub themes: BTreeMap<u64, crate::PluginThemeContribution>,
    attachment_sources: BTreeMap<u64, AttachmentSourceContribution>,
    pub composer_pills: BTreeMap<String, ComposerPillRegistration>,
    pub composer_pill_items: BTreeMap<u64, ComponentRegistration<crate::PluginComposerPillItem>>,
    /// `addComposerItem` and `addNewWorkspaceItem`, by their ids.
    pub composer_items: BTreeMap<u64, ComponentRegistration<String>>,
    pub new_workspace_items: BTreeMap<u64, ComponentRegistration<String>>,
    pub chat_footer_items: BTreeMap<u64, ComponentRegistration<String>>,
    pub reads_composers: bool,
    /// What the host published last, and what each mounted component read of it.
    pub composers: Arc<crate::PluginComposers>,
    pub composer_readers: BTreeMap<u64, BTreeSet<crate::composer::ComposerRead>>,
    pub composer_exports: Option<JsObject>,
    pub file_panels: BTreeMap<u64, ComponentRegistration<crate::PluginFilePanel>>,
    /// The file panels unmounted with their tab, until their cleanup asked.
    pub closed_file_tabs: BTreeSet<u64>,
    pub file_panel_exports: Option<JsObject>,
    /// What takes the events of each mounted `HtmlFrame`, by the ID it gave itself.
    pub html_frames: BTreeMap<String, JsFunction>,
    /// The states of `crate::press` each `Pressable` is in, by its instance and path.
    pub press_states: BTreeMap<(u64, String), u8>,
    /// What a press that goes on calls once it is long, with the number of its timer.
    pub long_presses: BTreeMap<(u64, String), (u64, JsFunction)>,
    /// The states a function of a `Pressable` read.
    pub press_reads: u8,
    /// What each mounted pill or sidebar item last passed to `openPopover`, by its instance.
    pub item_popovers: BTreeMap<u64, JsFunction>,
    /// Effect cleanups of unmounted components, run by the worker outside any borrow.
    pub pending_cleanups: Vec<JsFunction>,
    pub pending_operations: BTreeMap<u64, PendingOperation>,
    pub aborted_signals: BTreeSet<u64>,
    pub hooks: BTreeMap<(u64, String), Vec<HookSlot>>,
    pub instances: BTreeMap<u64, ComponentInstance>,
    pub rendering: Option<RenderingState>,
    pub dirty_instances: BTreeSet<u64>,
    pub next_registration_id: u64,
    pub next_abort_id: u64,
    pub next_context_id: u64,
    pub next_instance_id: u64,
    pub client_paseo: Option<JsObject>,
    /// The APIs of the other hosts, see `hosts.js`.
    pub paseo_hosts: Option<JsObject>,
    /// The directory the host published last, and how many it has published.
    pub entities: Arc<crate::PluginEntities>,
    pub entities_revision: u64,
    /// The mounted components that read it, and the kinds they read.
    pub entity_readers: BTreeMap<u64, BTreeSet<&'static str>>,
    /// What tells whether a component that read a kind would read something else now.
    entity_watches: BTreeMap<u64, Vec<(&'static str, JsFunction)>>,
    pub entity_exports: Option<JsObject>,
    /// What `sidebar_view.js` returned.
    pub sidebar_view_exports: Option<JsObject>,
    pub plugin_id: String,
    pub terminals_observed: bool,
    pub workspace_layouts: BTreeMap<String, JsObject>,
    /// Bumped per settings id when the daemon reports `plugin_settings_changed`.
    pub settings_generations: BTreeMap<String, u64>,
}

fn ids(items: &BTreeMap<u64, ComponentRegistration<String>>) -> Vec<String> {
    items.values().map(|item| item.metadata.clone()).collect()
}

impl PluginClientHostState {
    pub fn new(
        host: Arc<dyn PluginClientHost>,
        commands: Sender<WorkerCommand>,
        shared: SharedStateHandle,
        shallow_equal: JsFunction,
    ) -> Self {
        let entities = host.entities();
        Self {
            locale: host.locale(),
            host,
            commands,
            shared,
            shallow_equal,
            active: true,
            runtime_generation: NEXT_RUNTIME_GENERATION.fetch_add(1, Ordering::Relaxed),
            cleanup: None,
            cleanup_invoked: false,
            warned_invalid_sidebar_icon: false,
            warned_invalid_provider_icon: false,
            registrations: BTreeMap::new(),
            timeline_renderers: BTreeMap::new(),
            workspace_panels: BTreeMap::new(),
            screens: BTreeMap::new(),
            sidebar_header_items: BTreeMap::new(),
            sidebar_footer_items: BTreeMap::new(),
            sidebar_views: BTreeMap::new(),
            legacy_sidebar_items: BTreeMap::new(),
            workspace_row_badge_items: BTreeMap::new(),
            settings_screens: BTreeMap::new(),
            command_center_items: BTreeMap::new(),
            actions: BTreeMap::new(),
            skipped_actions: BTreeMap::new(),
            keybindings: BTreeMap::new(),
            slash_commands: BTreeMap::new(),
            timeline_transformers: BTreeMap::new(),
            timeline_projector: None,
            themes: BTreeMap::new(),
            attachment_sources: BTreeMap::new(),
            composer_pills: BTreeMap::new(),
            composer_pill_items: BTreeMap::new(),
            composer_items: BTreeMap::new(),
            new_workspace_items: BTreeMap::new(),
            chat_footer_items: BTreeMap::new(),
            reads_composers: false,
            composers: Arc::default(),
            composer_readers: BTreeMap::new(),
            composer_exports: None,
            file_panels: BTreeMap::new(),
            closed_file_tabs: BTreeSet::new(),
            file_panel_exports: None,
            html_frames: BTreeMap::new(),
            press_states: BTreeMap::new(),
            long_presses: BTreeMap::new(),
            press_reads: 0,
            item_popovers: BTreeMap::new(),
            pending_cleanups: Vec::new(),
            pending_operations: BTreeMap::new(),
            aborted_signals: BTreeSet::new(),
            hooks: BTreeMap::new(),
            instances: BTreeMap::new(),
            rendering: None,
            dirty_instances: BTreeSet::new(),
            next_registration_id: 1,
            next_abort_id: 1,
            next_context_id: 1,
            next_instance_id: 1,
            client_paseo: None,
            paseo_hosts: None,
            entities,
            entities_revision: 0,
            terminals_observed: false,
            entity_readers: BTreeMap::new(),
            entity_watches: BTreeMap::new(),
            entity_exports: None,
            sidebar_view_exports: None,
            plugin_id: String::new(),
            workspace_layouts: BTreeMap::new(),
            settings_generations: BTreeMap::new(),
        }
    }

    pub fn allocate_registration_id(&mut self) -> u64 {
        let id = self.next_registration_id;
        self.next_registration_id += 1;
        id
    }

    pub fn allocate_operation_id(&mut self) -> u64 {
        NEXT_OPERATION_ID.fetch_add(1, Ordering::Relaxed)
    }

    pub fn allocate_instance_id(&mut self) -> u64 {
        let id = self.next_instance_id;
        self.next_instance_id += 1;
        id
    }

    pub fn allocate_event_handler_id(&mut self) -> u64 {
        NEXT_EVENT_HANDLER_ID.fetch_add(1, Ordering::Relaxed)
    }

    pub fn contribution_snapshot(&self) -> PluginContributions {
        PluginContributions {
            screens: self.screens.values().map(|r| r.metadata.clone()).collect(),
            sidebar_header_items: self
                .sidebar_header_items
                .values()
                .map(|r| r.metadata.clone())
                .collect(),
            sidebar_footer_items: self
                .sidebar_footer_items
                .values()
                .map(|r| r.metadata.clone())
                .collect(),
            sidebar_views: self
                .sidebar_views
                .values()
                .map(|r| r.metadata.clone())
                .collect(),
            legacy_sidebar_items: self.legacy_sidebar_items.values().cloned().collect(),
            workspace_row_badge_items: self
                .workspace_row_badge_items
                .values()
                .map(|r| r.metadata.clone())
                .collect(),
            settings_screens: self
                .settings_screens
                .values()
                .map(|screen| screen.metadata.clone())
                .collect(),
            timeline_renderers: self
                .timeline_renderers
                .values()
                .map(|renderer| renderer.metadata.clone())
                .collect(),
            timeline_transformers: self
                .timeline_transformers
                .values()
                .map(|transformer| transformer.metadata.clone())
                .collect(),
            themes: self.themes.values().cloned().collect(),
            workspace_panels: self
                .workspace_panels
                .values()
                .map(|panel| panel.metadata.clone())
                .collect(),
            command_center_items: self
                .command_center_items
                .values()
                .filter_map(|item| {
                    let mut item = item.metadata.clone();
                    if let Some(id) = &item.action {
                        let mut actions = self.actions.values().map(|action| &action.metadata);
                        let action = actions.find(|action| action.id == *id)?;
                        item.title.clone_from(&action.title);
                        item.icon.clone_from(&action.icon);
                        item.context.clone_from(&action.context);
                    }
                    Some(item)
                })
                .collect(),
            actions: self.actions.values().map(|r| r.metadata.clone()).collect(),
            keybindings: self.keybindings.values().cloned().collect(),
            slash_commands: self
                .slash_commands
                .values()
                .map(|command| command.metadata.clone())
                .collect(),
            attachment_sources: self.attachment_sources.values().cloned().collect(),
            composer_pills: self.composer_pill_snapshot(),
            composer_pill_items: self
                .composer_pill_items
                .values()
                .map(|item| item.metadata.clone())
                .collect(),
            composer_items: ids(&self.composer_items),
            new_workspace_items: ids(&self.new_workspace_items),
            chat_footer_items: ids(&self.chat_footer_items),
            reads_composers: self.reads_composers,
            file_panels: self
                .file_panels
                .values()
                .map(|panel| panel.metadata.clone())
                .collect(),
        }
    }

    /// Pills in registration order: keys sort as text, so `pill-1-10` would precede `pill-1-9`.
    fn composer_pill_snapshot(&self) -> Vec<ComposerPillContribution> {
        let mut pills: Vec<_> = self.composer_pills.values().collect();
        pills.sort_by_key(|pill| pill.registration_id);
        pills
            .into_iter()
            .map(|pill| pill.metadata.clone())
            .collect()
    }

    pub fn publish_composer_pills(&self) {
        replace_composer_pills(&self.shared, self.composer_pill_snapshot());
    }

    /// Drops a component's hooks: its subscriptions stop and its effect cleanups are queued.
    pub fn drop_hooks(&mut self, slots: Vec<HookSlot>) {
        cancel_removed_subscriptions(&slots, &[], self);
        self.pending_cleanups
            .extend(slots.into_iter().filter_map(|slot| match slot {
                HookSlot::Effect { cleanup, .. } => cleanup,
                _ => None,
            }));
    }

    pub fn publish_contributions(&self) {
        replace_contributions(&self.shared, self.contribution_snapshot());
    }

    /// Queue a re-render of every mounted instance that reads settings `id`.
    pub fn mark_settings_dirty(&mut self, id: &str) {
        for ((instance_id, _), slots) in &self.hooks {
            if slots
                .iter()
                .any(|slot| matches!(slot, HookSlot::Settings { id: key, .. } if key == id))
            {
                self.dirty_instances.insert(*instance_id);
            }
        }
    }

    /// Settings `id` changed outside this runtime: host-scoped `useSettings` hooks load again.
    pub fn settings_changed(&mut self, id: &str) {
        *self.settings_generations.entry(id.to_owned()).or_default() += 1;
        self.mark_settings_dirty(id);
    }

    /// Takes a new directory. Returns, by component, what tells whether it has to render again.
    pub fn set_entities(
        &mut self,
        entities: Arc<crate::PluginEntities>,
    ) -> Vec<(u64, Vec<JsFunction>)> {
        let old = std::mem::replace(&mut self.entities, entities);
        self.entities_revision += 1;
        let changed = |kind: &&str| match *kind {
            "workspaces" => old.workspaces != self.entities.workspaces,
            "agents" => old.agents != self.entities.agents,
            "terminals" => {
                old.terminals != self.entities.terminals
                    || old.terminal_errors != self.entities.terminal_errors
            }
            "hosts" => old.hosts != self.entities.hosts,
            _ => old.projects != self.entities.projects,
        };
        let watches = self.entity_watches.iter().map(|(id, watches)| {
            let watches = watches.iter().filter(|(kind, _)| changed(kind));
            (*id, watches.map(|(_, watch)| watch.clone()).collect())
        });
        watches.collect()
    }

    /// The component that is about to render reads the directory anew.
    pub fn forget_entity_reads(&mut self, id: u64) {
        self.entity_readers.remove(&id);
        self.entity_watches.remove(&id);
    }

    pub fn set_composers(&mut self, composers: Arc<crate::PluginComposers>) {
        let old = std::mem::replace(&mut self.composers, composers);
        let readers = self.composer_readers.iter();
        let readers = readers.filter(|(_, reads)| {
            let mut reads = reads.iter();
            reads.any(|read| read.of(&old) != read.of(&self.composers))
        });
        self.dirty_instances.extend(readers.map(|(id, _)| *id));
    }

    pub fn attachment_source(&self, id: &str) -> Option<&AttachmentSourceContribution> {
        self.attachment_sources
            .values()
            .find(|source| source.id == id)
    }

    /// Tells the host once the last component that read its terminals is gone. Call it between
    /// renders: a component gives its reads up when it starts to render.
    pub fn settle_terminals(&mut self) {
        let mut readers = self.entity_readers.values();
        if self.terminals_observed && !readers.any(|kinds| kinds.contains("terminals")) {
            self.terminals_observed = false;
            crate::types::emit_event(&self.shared, PluginUiEvent::TerminalsObserved(false));
        }
    }

    pub fn unmount_instance(&mut self, id: u64) {
        self.forget_entity_reads(id);
        self.composer_readers.remove(&id);
        self.dirty_instances.remove(&id);
        let _ = self.instances.remove(&id);
        self.item_popovers.remove(&id);
        self.press_states.retain(|(instance, _), _| *instance != id);
        self.long_presses.retain(|(instance, _), _| *instance != id);
        let scopes: Vec<_> = self
            .hooks
            .keys()
            .filter(|(instance_id, _)| *instance_id == id)
            .cloned()
            .collect();
        for scope in scopes {
            if let Some(slots) = self.hooks.remove(&scope) {
                self.drop_hooks(slots);
            }
        }
    }

    pub fn rollback_contributions(&mut self) {
        self.registrations.clear();
        self.timeline_renderers.clear();
        self.workspace_panels.clear();
        self.screens.clear();
        self.sidebar_header_items.clear();
        self.sidebar_footer_items.clear();
        self.sidebar_views.clear();
        self.legacy_sidebar_items.clear();
        self.workspace_row_badge_items.clear();
        self.settings_screens.clear();
        self.command_center_items.clear();
        self.actions.clear();
        self.skipped_actions.clear();
        self.keybindings.clear();
        self.slash_commands.clear();
        self.timeline_transformers.clear();
        self.themes.clear();
        self.attachment_sources.clear();
        self.composer_pills.clear();
        self.composer_pill_items.clear();
        self.composer_items.clear();
        self.new_workspace_items.clear();
        self.chat_footer_items.clear();
        self.file_panels.clear();
        self.item_popovers.clear();
        self.instances.clear();
        self.entity_readers.clear();
        self.entity_watches.clear();
        self.composer_readers.clear();
        self.hooks.clear();
        self.dirty_instances.clear();
        self.rendering = None;
        self.publish_contributions();
    }

    pub fn remove_all_contributions(&mut self) {
        self.rollback_contributions();
    }
}

#[derive(Clone)]
pub(crate) struct HostStateHandle(pub Rc<RefCell<PluginClientHostState>>);

impl HostStateHandle {
    pub fn get(context: &Context) -> Result<Self, JsError> {
        context.get_data::<Self>().cloned().ok_or_else(|| {
            JsNativeError::typ()
                .with_message("plugin client host state is unavailable")
                .into()
        })
    }
}

#[derive(Clone, Trace, Finalize)]
struct ShallowEqualCaptures {
    get_prototype_of: JsFunction,
    object_entries: JsFunction,
    get_own_property_descriptor: JsFunction,
    map_constructor: JsObject,
    map_prototype: JsObject,
    array_prototype: JsObject,
    array_values: JsFunction,
    array_iterator_prototype: JsObject,
    array_iterator_next: JsFunction,
    iterator_prototype: JsObject,
    iterator_symbol_iterator: JsFunction,
    map_iterator_prototype: JsObject,
    map_iterator_next: JsFunction,
    map_entries: JsFunction,
    map_get: JsFunction,
    map_has: JsFunction,
    map_set: JsFunction,
    map_size_get: JsFunction,
}

fn intrinsic_function(
    object: &JsObject,
    name: &str,
    context: &mut Context,
) -> JsResult<JsFunction> {
    object
        .get(JsString::from(name), context)?
        .as_function()
        .ok_or_else(|| type_error(format!("Object intrinsic {name} is unavailable")))
}

fn intrinsic_accessor_getter(
    object: &JsObject,
    name: &str,
    get_own_property_descriptor: &JsFunction,
    context: &mut Context,
) -> JsResult<JsFunction> {
    let key: JsValue = JsString::from(name).into();
    let descriptor = get_own_property_descriptor.call(
        &JsValue::undefined(),
        &[JsValue::from(object.clone()), key],
        context,
    )?;
    let Some(descriptor) = descriptor.as_object() else {
        return Err(type_error(format!(
            "Object intrinsic accessor {name} is unavailable"
        )));
    };
    descriptor
        .get(js_string!("get"), context)?
        .as_function()
        .ok_or_else(|| type_error(format!("Object intrinsic accessor {name} is unavailable")))
}

pub(crate) fn install_shallow_equal(context: &mut Context) -> JsResult<JsFunction> {
    let (
        object_constructor,
        map_constructor,
        map_prototype,
        array_prototype,
        array_iterator_prototype,
        map_iterator_prototype,
    ) = {
        let intrinsics = context.intrinsics();
        let constructors = intrinsics.constructors();
        (
            constructors.object().constructor(),
            constructors.map().constructor(),
            constructors.map().prototype(),
            constructors.array().prototype(),
            intrinsics.objects().iterator_prototypes().array(),
            intrinsics.objects().iterator_prototypes().map(),
        )
    };
    let get_prototype_of = intrinsic_function(&object_constructor, "getPrototypeOf", context)?;
    let object_entries = intrinsic_function(&object_constructor, "entries", context)?;
    let get_own_property_descriptor =
        intrinsic_function(&object_constructor, "getOwnPropertyDescriptor", context)?;
    let iterator_prototype = get_prototype_of
        .call(
            &JsValue::undefined(),
            &[JsValue::from(map_iterator_prototype.clone())],
            context,
        )?
        .as_object()
        .ok_or_else(|| type_error("iterator prototype is unavailable"))?;
    let iterator_symbol_iterator = iterator_prototype
        .get(JsSymbol::iterator(), context)?
        .as_function()
        .ok_or_else(|| type_error("iterator Symbol.iterator intrinsic is unavailable"))?;
    let array_values = intrinsic_function(&array_prototype, "values", context)?;
    let array_iterator_next = intrinsic_function(&array_iterator_prototype, "next", context)?;
    let map_entries = intrinsic_function(&map_prototype, "entries", context)?;
    let map_get = intrinsic_function(&map_prototype, "get", context)?;
    let map_has = intrinsic_function(&map_prototype, "has", context)?;
    let map_set = intrinsic_function(&map_prototype, "set", context)?;
    let map_size_get = intrinsic_accessor_getter(
        &map_prototype,
        "size",
        &get_own_property_descriptor,
        context,
    )?;
    let map_iterator_next = intrinsic_function(&map_iterator_prototype, "next", context)?;
    Ok(NativeFunction::from_copy_closure_with_captures(
        shallow_equal_intrinsic,
        ShallowEqualCaptures {
            get_prototype_of,
            object_entries,
            get_own_property_descriptor,
            map_constructor,
            map_prototype,
            array_prototype,
            array_values,
            array_iterator_prototype,
            array_iterator_next,
            iterator_prototype,
            iterator_symbol_iterator,
            map_iterator_prototype,
            map_iterator_next,
            map_entries,
            map_get,
            map_has,
            map_set,
            map_size_get,
        },
    )
    .to_js_function(context.realm()))
}

fn shallow_equal_intrinsic(
    _this: &JsValue,
    args: &[JsValue],
    captures: &ShallowEqualCaptures,
    context: &mut Context,
) -> JsResult<JsValue> {
    let left = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let right = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    let iteration_budget = Cell::new(crate::runtime::PLUGIN_LOOP_ITERATION_LIMIT);
    Ok(shallow_equal_values(&left, &right, captures, &iteration_budget, context)?.into())
}

fn shallow_equal_values(
    left: &JsValue,
    right: &JsValue,
    captures: &ShallowEqualCaptures,
    iteration_budget: &Cell<u64>,
    context: &mut Context,
) -> JsResult<bool> {
    if JsValue::same_value(left, right) {
        return Ok(true);
    }
    if left.type_of() != "object"
        || left.is_null()
        || right.type_of() != "object"
        || right.is_null()
    {
        return Ok(false);
    }
    let Some(left_object) = left.as_object() else {
        return Ok(false);
    };
    let Some(right_object) = right.as_object() else {
        return Ok(false);
    };

    let left_prototype = captures.get_prototype_of.call(
        &JsValue::undefined(),
        std::slice::from_ref(left),
        context,
    )?;
    let right_prototype = captures.get_prototype_of.call(
        &JsValue::undefined(),
        std::slice::from_ref(right),
        context,
    )?;
    if !JsValue::same_value(&left_prototype, &right_prototype) {
        return Ok(false);
    }

    let left_iterable = left_object.has_property(JsSymbol::iterator(), context)?;
    if left_iterable {
        let right_iterable = right_object.has_property(JsSymbol::iterator(), context)?;
        if right_iterable {
            let left_has_entries = left_object.has_property(js_string!("entries"), context)?;
            if left_has_entries {
                let right_has_entries =
                    right_object.has_property(js_string!("entries"), context)?;
                if right_has_entries {
                    return compare_entries(
                        &left_object,
                        &right_object,
                        captures,
                        iteration_budget,
                        context,
                    );
                }
            }
            return compare_iterables(&left_object, &right_object, iteration_budget, context);
        }
    }

    compare_plain_objects(left, right, captures, iteration_budget, context)
}

fn compare_native_maps(
    left: &JsObject,
    right: &JsObject,
    captures: &ShallowEqualCaptures,
    context: &mut Context,
) -> JsResult<Option<bool>> {
    let both_maps = left.downcast_ref::<OrderedMap<JsValue>>().is_some()
        && right.downcast_ref::<OrderedMap<JsValue>>().is_some();
    if both_maps {
        if native_map_operations_unchanged(left, captures, context)?
            && native_map_operations_unchanged(right, captures, context)?
        {
            let left = left
                .downcast_ref::<OrderedMap<JsValue>>()
                .ok_or_else(|| type_error("Map object is missing its internal entries"))?;
            let right = right
                .downcast_ref::<OrderedMap<JsValue>>()
                .ok_or_else(|| type_error("Map object is missing its internal entries"))?;
            return Ok(Some(ordered_maps_equal(&left, &right)));
        }
        return Ok(None);
    }

    Ok(None)
}

fn ordered_maps_equal(left: &OrderedMap<JsValue>, right: &OrderedMap<JsValue>) -> bool {
    left.len() == right.len()
        && left.iter().all(|(key, value)| {
            right
                .get(key)
                .is_some_and(|right_value| JsValue::same_value(value, right_value))
        })
}

enum PropertyDescriptorLookup {
    Found(JsValue),
    Missing,
    Opaque,
}

fn lookup_property_descriptor_state<K>(
    object: &JsObject,
    key: K,
    captures: &ShallowEqualCaptures,
    context: &mut Context,
) -> JsResult<PropertyDescriptorLookup>
where
    K: Into<PropertyKey>,
{
    let key = key.into();
    let mut current = object.clone();
    for _ in 0..128 {
        if current.is::<Proxy>() {
            return Ok(PropertyDescriptorLookup::Opaque);
        }
        let descriptor = captures.get_own_property_descriptor.call(
            &JsValue::undefined(),
            &[JsValue::from(current.clone()), JsValue::from(&key)],
            context,
        )?;
        if !descriptor.is_undefined() {
            return Ok(PropertyDescriptorLookup::Found(descriptor));
        }
        let prototype = captures.get_prototype_of.call(
            &JsValue::undefined(),
            &[JsValue::from(current)],
            context,
        )?;
        let Some(prototype) = prototype.as_object() else {
            return Ok(PropertyDescriptorLookup::Missing);
        };
        current = prototype;
    }
    Err(type_error("prototype chain lookup exceeded its budget"))
}

fn lookup_property_descriptor<K>(
    object: &JsObject,
    key: K,
    captures: &ShallowEqualCaptures,
    context: &mut Context,
) -> JsResult<Option<JsValue>>
where
    K: Into<PropertyKey>,
{
    match lookup_property_descriptor_state(object, key, captures, context)? {
        PropertyDescriptorLookup::Found(descriptor) => Ok(Some(descriptor)),
        PropertyDescriptorLookup::Missing | PropertyDescriptorLookup::Opaque => Ok(None),
    }
}

fn lookup_data_property_matches<K>(
    object: &JsObject,
    key: K,
    expected: &JsFunction,
    captures: &ShallowEqualCaptures,
    context: &mut Context,
) -> JsResult<bool>
where
    K: Into<PropertyKey>,
{
    let Some(descriptor) = lookup_property_descriptor(object, key, captures, context)? else {
        return Ok(false);
    };
    let getter = get_value_property(&descriptor, js_string!("get"), context)?;
    if !getter.is_undefined() {
        return Ok(false);
    }
    let setter = get_value_property(&descriptor, js_string!("set"), context)?;
    if !setter.is_undefined() {
        return Ok(false);
    }
    let value = get_value_property(&descriptor, js_string!("value"), context)?;
    Ok(JsValue::same_value(
        &value,
        &JsValue::from(expected.clone()),
    ))
}

fn lookup_accessor_getter_matches<K>(
    object: &JsObject,
    key: K,
    expected: &JsFunction,
    captures: &ShallowEqualCaptures,
    context: &mut Context,
) -> JsResult<bool>
where
    K: Into<PropertyKey>,
{
    let Some(descriptor) = lookup_property_descriptor(object, key, captures, context)? else {
        return Ok(false);
    };
    let getter = get_value_property(&descriptor, js_string!("get"), context)?;
    Ok(JsValue::same_value(
        &getter,
        &JsValue::from(expected.clone()),
    ))
}

fn lookup_close_behavior_unchanged(
    object: &JsObject,
    captures: &ShallowEqualCaptures,
    context: &mut Context,
) -> JsResult<bool> {
    let descriptor =
        match lookup_property_descriptor_state(object, js_string!("return"), captures, context)? {
            PropertyDescriptorLookup::Found(descriptor) => descriptor,
            PropertyDescriptorLookup::Missing => return Ok(true),
            PropertyDescriptorLookup::Opaque => return Ok(false),
        };
    let getter = get_value_property(&descriptor, js_string!("get"), context)?;
    if !getter.is_undefined() {
        return Ok(false);
    }
    let setter = get_value_property(&descriptor, js_string!("set"), context)?;
    if !setter.is_undefined() {
        return Ok(false);
    }
    let value = get_value_property(&descriptor, js_string!("value"), context)?;
    Ok(value.is_null_or_undefined())
}

fn intrinsic_map_operations_unchanged(
    captures: &ShallowEqualCaptures,
    context: &mut Context,
) -> JsResult<bool> {
    if !lookup_data_property_matches(
        &captures.map_prototype,
        js_string!("entries"),
        &captures.map_entries,
        captures,
        context,
    )? {
        return Ok(false);
    }
    if !lookup_data_property_matches(
        &captures.map_prototype,
        JsSymbol::iterator(),
        &captures.map_entries,
        captures,
        context,
    )? {
        return Ok(false);
    }
    if !lookup_data_property_matches(
        &captures.map_prototype,
        js_string!("get"),
        &captures.map_get,
        captures,
        context,
    )? {
        return Ok(false);
    }
    if !lookup_data_property_matches(
        &captures.map_prototype,
        js_string!("has"),
        &captures.map_has,
        captures,
        context,
    )? {
        return Ok(false);
    }
    if !lookup_data_property_matches(
        &captures.map_prototype,
        js_string!("set"),
        &captures.map_set,
        captures,
        context,
    )? {
        return Ok(false);
    }
    if !lookup_accessor_getter_matches(
        &captures.map_prototype,
        js_string!("size"),
        &captures.map_size_get,
        captures,
        context,
    )? {
        return Ok(false);
    }
    if !lookup_data_property_matches(
        &captures.map_iterator_prototype,
        js_string!("next"),
        &captures.map_iterator_next,
        captures,
        context,
    )? {
        return Ok(false);
    }
    if !lookup_close_behavior_unchanged(&captures.map_iterator_prototype, captures, context)? {
        return Ok(false);
    }
    if !lookup_data_property_matches(
        &captures.array_prototype,
        JsSymbol::iterator(),
        &captures.array_values,
        captures,
        context,
    )? {
        return Ok(false);
    }
    if !lookup_data_property_matches(
        &captures.array_iterator_prototype,
        js_string!("next"),
        &captures.array_iterator_next,
        captures,
        context,
    )? {
        return Ok(false);
    }
    if !lookup_close_behavior_unchanged(&captures.array_iterator_prototype, captures, context)? {
        return Ok(false);
    }
    lookup_data_property_matches(
        &captures.iterator_prototype,
        JsSymbol::iterator(),
        &captures.iterator_symbol_iterator,
        captures,
        context,
    )
}

fn native_map_operations_unchanged(
    object: &JsObject,
    captures: &ShallowEqualCaptures,
    context: &mut Context,
) -> JsResult<bool> {
    if !lookup_data_property_matches(
        object,
        js_string!("entries"),
        &captures.map_entries,
        captures,
        context,
    )? {
        return Ok(false);
    }
    if !lookup_data_property_matches(
        object,
        JsSymbol::iterator(),
        &captures.map_entries,
        captures,
        context,
    )? {
        return Ok(false);
    }
    if !lookup_data_property_matches(
        object,
        js_string!("get"),
        &captures.map_get,
        captures,
        context,
    )? {
        return Ok(false);
    }
    if !lookup_data_property_matches(
        object,
        js_string!("has"),
        &captures.map_has,
        captures,
        context,
    )? {
        return Ok(false);
    }
    if !lookup_accessor_getter_matches(
        object,
        js_string!("size"),
        &captures.map_size_get,
        captures,
        context,
    )? {
        return Ok(false);
    }
    intrinsic_map_operations_unchanged(captures, context)
}

fn compare_entries(
    left: &JsObject,
    right: &JsObject,
    captures: &ShallowEqualCaptures,
    iteration_budget: &Cell<u64>,
    context: &mut Context,
) -> JsResult<bool> {
    let left = entry_object(left, captures, iteration_budget, context)?;
    let right = entry_object(right, captures, iteration_budget, context)?;
    if let (Some(left_object), Some(right_object)) = (left.as_object(), right.as_object())
        && let Some(equal) = compare_native_maps(&left_object, &right_object, captures, context)?
    {
        return Ok(equal);
    }
    compare_entry_objects(&left, &right, iteration_budget, context)
}

fn entry_object(
    object: &JsObject,
    captures: &ShallowEqualCaptures,
    iteration_budget: &Cell<u64>,
    context: &mut Context,
) -> JsResult<JsValue> {
    let object_value = JsValue::from(object.clone());
    let map_constructor = JsValue::from(captures.map_constructor.clone());
    if object_value.instance_of(&map_constructor, context)? {
        return Ok(object_value);
    }

    let entries_method = object.get(js_string!("entries"), context)?;
    let Some(entries_method) = entries_method.as_callable() else {
        return Err(type_error("object entries method is not callable"));
    };
    let entries = entries_method.call(&object_value, &[], context)?;
    construct_entry_map(&entries, captures, iteration_budget, context)
}

fn compare_plain_objects(
    left: &JsValue,
    right: &JsValue,
    captures: &ShallowEqualCaptures,
    iteration_budget: &Cell<u64>,
    context: &mut Context,
) -> JsResult<bool> {
    let left = object_entry_object(left, captures, iteration_budget, context)?;
    let right = object_entry_object(right, captures, iteration_budget, context)?;
    compare_entry_objects(&left, &right, iteration_budget, context)
}

fn object_entries_method(
    _this: &JsValue,
    _args: &[JsValue],
    (object, object_entries): &(JsValue, JsFunction),
    context: &mut Context,
) -> JsResult<JsValue> {
    object_entries.call(&JsValue::undefined(), std::slice::from_ref(object), context)
}

fn object_entry_object(
    object: &JsValue,
    captures: &ShallowEqualCaptures,
    iteration_budget: &Cell<u64>,
    context: &mut Context,
) -> JsResult<JsValue> {
    let entries = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure_with_captures(
            object_entries_method,
            (object.clone(), captures.object_entries.clone()),
        ),
    )
    .name(js_string!("entries"))
    .length(0)
    .constructor(false)
    .build();
    let mut wrapper = ObjectInitializer::new(context);
    wrapper.property(js_string!("entries"), entries, Attribute::all());
    let wrapper = wrapper.build();
    entry_object(&wrapper, captures, iteration_budget, context)
}

fn compare_entry_objects(
    left: &JsValue,
    right: &JsValue,
    iteration_budget: &Cell<u64>,
    context: &mut Context,
) -> JsResult<bool> {
    let Some(left_object) = left.as_object() else {
        return Err(type_error("entry comparison did not produce an object"));
    };
    let Some(right_object) = right.as_object() else {
        return Err(type_error("entry comparison did not produce an object"));
    };
    compare_entry_objects_observable(&left_object, &right_object, iteration_budget, context)
}

fn compare_entry_objects_observable(
    left: &JsObject,
    right: &JsObject,
    iteration_budget: &Cell<u64>,
    context: &mut Context,
) -> JsResult<bool> {
    let left_size = left.get(js_string!("size"), context)?;
    let right_size = right.get(js_string!("size"), context)?;
    if !left_size.strict_equals(&right_size) {
        return Ok(false);
    }

    let left_value = JsValue::from(left.clone());
    let right_value = JsValue::from(right.clone());
    let iterator = get_sync_iterator(&left_value, context)?;
    loop {
        let result = sync_iterator_next(&iterator, iteration_budget, context)?;
        if !result.is_object() {
            return Err(type_error("iterator result was not an object"));
        }
        let done = get_value_property(&result, js_string!("done"), context)?;
        if done.to_boolean() {
            return Ok(true);
        }
        let entry = get_value_property(&result, js_string!("value"), context)?;
        let pair = unpack_entry_pair(&entry, iteration_budget, context);
        let (key, value) = close_on_error(&iterator.iterator, pair, context)?;

        let has = call_value_method(
            &right_value,
            js_string!("has"),
            std::slice::from_ref(&key),
            context,
        );
        let has = close_on_error(&iterator.iterator, has, context)?;
        if !has.to_boolean() {
            close_iterator(&iterator.iterator, Ok(JsValue::undefined()), context)?;
            return Ok(false);
        }
        let right_value = call_value_method(&right_value, js_string!("get"), &[key], context);
        let right_value = close_on_error(&iterator.iterator, right_value, context)?;
        if !JsValue::same_value(&value, &right_value) {
            close_iterator(&iterator.iterator, Ok(JsValue::undefined()), context)?;
            return Ok(false);
        }
    }
}

struct SyncIterator {
    iterator: JsValue,
    next_method: JsValue,
}

fn get_sync_iterator(value: &JsValue, context: &mut Context) -> JsResult<SyncIterator> {
    let method = get_value_property(value, JsSymbol::iterator(), context)?;
    if method.is_null_or_undefined() {
        return Err(type_error("value is not iterable"));
    }
    let Some(method) = method.as_callable() else {
        return Err(type_error("value iterator method is not callable"));
    };
    let iterator = method.call(value, &[], context)?;
    if !iterator.is_object() {
        return Err(type_error("returned iterator is not an object"));
    }
    let next_method = get_value_property(&iterator, js_string!("next"), context)?;
    Ok(SyncIterator {
        iterator,
        next_method,
    })
}

fn destructuring_next_value(
    iterator: &SyncIterator,
    done: bool,
    iteration_budget: &Cell<u64>,
    context: &mut Context,
) -> JsResult<(JsValue, bool)> {
    if done {
        return Ok((JsValue::undefined(), true));
    }
    let result = sync_iterator_next(iterator, iteration_budget, context)?;
    if !result.is_object() {
        return Err(type_error("iterator result was not an object"));
    }
    let result_done = get_value_property(&result, js_string!("done"), context)?;
    if result_done.to_boolean() {
        return Ok((JsValue::undefined(), true));
    }
    let value = get_value_property(&result, js_string!("value"), context)?;
    Ok((value, false))
}

fn unpack_entry_pair(
    entry: &JsValue,
    iteration_budget: &Cell<u64>,
    context: &mut Context,
) -> JsResult<(JsValue, JsValue)> {
    let iterator = get_sync_iterator(entry, context)?;
    let (key, done) = destructuring_next_value(&iterator, false, iteration_budget, context)?;
    let (value, done) = destructuring_next_value(&iterator, done, iteration_budget, context)?;
    if !done {
        close_iterator(&iterator.iterator, Ok(JsValue::undefined()), context)?;
    }
    Ok((key, value))
}

fn sync_iterator_next(
    iterator: &SyncIterator,
    iteration_budget: &Cell<u64>,
    context: &mut Context,
) -> JsResult<JsValue> {
    consume_iteration_step(iteration_budget)?;
    let Some(next) = iterator.next_method.as_callable() else {
        return Err(type_error("iterator next method is not callable"));
    };
    next.call(&iterator.iterator, &[], context)
}

fn consume_iteration_step(iteration_budget: &Cell<u64>) -> JsResult<()> {
    let remaining = iteration_budget.get();
    if remaining == 0 {
        return Err(boa_engine::error::RuntimeLimitError::LoopIteration.into());
    }
    iteration_budget.set(remaining - 1);
    Ok(())
}

fn close_iteration_error<T>(
    iterator: &JsValue,
    error: JsError,
    context: &mut Context,
) -> JsResult<T> {
    let error = match close_iterator(iterator, Err(error), context) {
        Err(error) => error,
        Ok(_) => type_error("iterator close did not propagate the iteration error"),
    };
    Err(error)
}

fn close_on_error<T>(
    iterator: &JsValue,
    result: JsResult<T>,
    context: &mut Context,
) -> JsResult<T> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => close_iteration_error(iterator, error, context),
    }
}

fn close_iterator(
    iterator: &JsValue,
    completion: JsResult<JsValue>,
    context: &mut Context,
) -> JsResult<JsValue> {
    let inner_result = match get_value_property(iterator, js_string!("return"), context) {
        Ok(method) if method.is_null_or_undefined() => return completion,
        Ok(method) => {
            let Some(method) = method.as_callable() else {
                completion?;
                return Err(type_error("iterator return method is not callable"));
            };
            method.call(iterator, &[], context)
        }
        Err(error) => {
            completion?;
            return Err(error);
        }
    };
    let completion = completion?;
    let inner_result = inner_result?;
    if inner_result.is_object() {
        Ok(completion)
    } else {
        Err(type_error("iterator return result was not an object"))
    }
}

fn construct_entry_map(
    entries: &JsValue,
    captures: &ShallowEqualCaptures,
    iteration_budget: &Cell<u64>,
    context: &mut Context,
) -> JsResult<JsValue> {
    let map_object = captures.map_constructor.construct(&[], None, context)?;
    let map = JsValue::from(map_object.clone());
    let adder = map_object.get(js_string!("set"), context)?;
    let Some(adder) = adder.as_callable() else {
        return Err(type_error(
            "constructor `Map` cannot use non-callable adder",
        ));
    };
    let iterator = get_sync_iterator(entries, context)?;
    loop {
        let result = sync_iterator_next(&iterator, iteration_budget, context)?;
        if !result.is_object() {
            return Err(type_error("iterator result was not an object"));
        }
        let done = get_value_property(&result, js_string!("done"), context)?;
        if done.to_boolean() {
            return Ok(map.clone());
        }
        let entry = get_value_property(&result, js_string!("value"), context)?;
        let Some(entry) = entry.as_object() else {
            return close_iteration_error(
                &iterator.iterator,
                type_error("cannot get key and value from primitive item of `iterable`"),
                context,
            );
        };
        let key = entry.get(0, context);
        let key = close_on_error(&iterator.iterator, key, context)?;
        let value = entry.get(1, context);
        let value = close_on_error(&iterator.iterator, value, context)?;
        let status = adder.call(&map, &[key, value], context);
        close_on_error(&iterator.iterator, status, context)?;
    }
}

fn compare_iterables(
    left: &JsObject,
    right: &JsObject,
    iteration_budget: &Cell<u64>,
    context: &mut Context,
) -> JsResult<bool> {
    let left_value = JsValue::from(left.clone());
    let right_value = JsValue::from(right.clone());
    let left_iterator = call_value_method(&left_value, JsSymbol::iterator(), &[], context)?;
    let right_iterator = call_value_method(&right_value, JsSymbol::iterator(), &[], context)?;
    let mut left_result = dynamic_iterator_next(&left_iterator, iteration_budget, context)?;
    let mut right_result = dynamic_iterator_next(&right_iterator, iteration_budget, context)?;

    while !value_done(&left_result, context)? && !value_done(&right_result, context)? {
        let left_value = get_value_property(&left_result, js_string!("value"), context)?;
        let right_value = get_value_property(&right_result, js_string!("value"), context)?;
        if !JsValue::same_value(&left_value, &right_value) {
            return Ok(false);
        }
        left_result = dynamic_iterator_next(&left_iterator, iteration_budget, context)?;
        right_result = dynamic_iterator_next(&right_iterator, iteration_budget, context)?;
    }

    Ok(value_done(&left_result, context)? && value_done(&right_result, context)?)
}

fn dynamic_iterator_next(
    iterator: &JsValue,
    iteration_budget: &Cell<u64>,
    context: &mut Context,
) -> JsResult<JsValue> {
    consume_iteration_step(iteration_budget)?;
    call_value_method(iterator, js_string!("next"), &[], context)
}

fn get_value_property<K>(value: &JsValue, key: K, context: &mut Context) -> JsResult<JsValue>
where
    K: Into<PropertyKey>,
{
    value.to_object(context)?.get(key, context)
}

fn call_value_method<K>(
    value: &JsValue,
    key: K,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue>
where
    K: Into<PropertyKey>,
{
    let method = get_value_property(value, key, context)?;
    let Some(method) = method.as_callable() else {
        return Err(type_error("iterated method is not callable"));
    };
    method.call(value, args, context)
}

fn value_done(value: &JsValue, context: &mut Context) -> JsResult<bool> {
    Ok(get_value_property(value, js_string!("done"), context)?.to_boolean())
}

pub(crate) fn host_module(specifier: &str, context: &mut Context) -> JsResult<Module> {
    match specifier {
        HOST_PLUGIN => Ok(create_synthetic_module(
            specifier,
            &[
                "defineRpc",
                "defineAttachmentSource",
                "defineSubscription",
                "defineSettings",
                "settingsRpc",
            ],
            init_plugin_module,
            context,
        )),
        HOST_ZOD => {
            let mut names = vec!["z", "default"];
            names.extend(ZOD_EXPORTS.iter().map(|(name, _)| *name));
            Ok(create_synthetic_module(
                specifier,
                &names,
                init_zod_module,
                context,
            ))
        }
        HOST_PLUGIN_CLIENT => Ok(create_synthetic_module(
            specifier,
            &[
                "useWorkspace",
                "useRpc",
                "useSubscription",
                "useSettings",
                "useAgent",
                "useAgents",
                "useWorkspaces",
                "useProjects",
                "useTerminals",
                "useProject",
                "useTerminal",
                "useWorkspaceLayout",
                "usePaseo",
                "useComposer",
                "useComposers",
                "useNewWorkspace",
                "useFileUrl",
                "useFileText",
                "useFileBytes",
                "useActionScope",
                "useActionHandler",
                "useTabState",
                "useTranslation",
                "defineTranslations",
                "useHosts",
                "getPaseoClient",
                "openExternalUrl",
                "PluginWorkspaceUnavailableError",
                "PluginFileConflictError",
                "PluginFileDeletedError",
            ],
            init_client_module,
            context,
        )),
        HOST_PLUGIN_CLIENT_UI => Ok(create_synthetic_module(
            specifier,
            CLIENT_UI_COMPONENTS,
            init_client_ui_module,
            context,
        )),
        HOST_PLUGIN_CLIENT_REACT_NATIVE => Ok(create_synthetic_module(
            specifier,
            CLIENT_UI_COMPONENTS,
            init_client_ui_module,
            context,
        )),
        HOST_REACT => Ok(create_synthetic_module(
            specifier,
            REACT_EXPORTS,
            init_react_module,
            context,
        )),
        HOST_REACT_JSX_RUNTIME | HOST_PASEO_JSX_RUNTIME => Ok(create_synthetic_module(
            specifier,
            &["createElement", "jsx", "jsxs", "Fragment"],
            init_jsx_runtime_module,
            context,
        )),
        HOST_REACT_NATIVE => Ok(create_synthetic_module(
            specifier,
            REACT_NATIVE_EXPORTS,
            init_react_native_module,
            context,
        )),
        HOST_REACT_QUERY => Ok(create_synthetic_module(
            specifier,
            &["useMutation", "useQuery", "useQueryClient"],
            init_react_query_module,
            context,
        )),
        _ => Err(type_error(format!(
            "unsupported module {specifier:?}: host module is not implemented in the plugin client runtime"
        ))),
    }
}

pub(crate) const CLIENT_REQUIRE_HOSTS: &[&str] = &[
    HOST_PLUGIN,
    HOST_PLUGIN_CLIENT,
    HOST_PLUGIN_CLIENT_UI,
    HOST_PLUGIN_CLIENT_REACT_NATIVE,
    HOST_REACT,
    HOST_REACT_JSX_RUNTIME,
    HOST_REACT_NATIVE,
    HOST_REACT_QUERY,
    HOST_ZOD,
];

pub(crate) fn is_implemented_host(specifier: &str) -> bool {
    specifier == HOST_PASEO_JSX_RUNTIME || CLIENT_REQUIRE_HOSTS.contains(&specifier)
}

fn create_synthetic_module(
    specifier: &str,
    export_names: &[&str],
    initializer: fn(&SyntheticModule, &mut Context) -> JsResult<()>,
    context: &mut Context,
) -> Module {
    let export_names = export_names
        .iter()
        .map(|name| JsString::from(*name))
        .collect::<Vec<_>>();
    Module::synthetic(
        export_names.as_slice(),
        SyntheticModuleInitializer::from_copy_closure(initializer),
        Some(PathBuf::from(specifier)),
        None,
        context,
    )
}

type NativeCallback = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;

fn init_plugin_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    let define_rpc = NativeFunction::from_copy_closure(define_rpc).to_js_function(context.realm());
    // The SDK helper is an identity function. Validate on registration.
    let define_source = NativeFunction::from_copy_closure(|_, args, _| {
        Ok(args.first().cloned().unwrap_or_else(JsValue::undefined))
    })
    .to_js_function(context.realm());
    module.set_export(&js_string!("defineAttachmentSource"), define_source.into())?;
    module.set_export(&js_string!("defineRpc"), define_rpc.clone().into())?;
    module.set_export(&js_string!("defineSubscription"), define_rpc.clone().into())?;
    module.set_export(
        &js_string!("defineSettings"),
        context.eval(boa_engine::Source::from_bytes(DEFINE_SETTINGS))?,
    )?;
    let z = create_zod(context)?;
    let settings_rpc = context
        .eval(boa_engine::Source::from_bytes(SETTINGS_RPC))?
        .as_callable()
        .ok_or_else(|| type_error("settingsRpc factory is not callable"))?
        .call(
            &JsValue::undefined(),
            &[define_rpc.into(), z.into()],
            context,
        )?;
    module.set_export(&js_string!("settingsRpc"), settings_rpc)?;
    Ok(())
}

// The daemon serves these methods for every host settings definition.
const SETTINGS_RPC: &str = r#"((defineRpc, z) => {
    const read = z.discriminatedUnion("status", [
        z.object({ status: z.literal("ready"), revision: z.string(), values: z.json() }),
        z.object({ status: z.literal("invalid"), revision: z.string(), error: z.string() }),
    ]);
    const write = z.discriminatedUnion("status", [
        z.object({ status: z.literal("saved"), revision: z.string(), values: z.json() }),
        z.object({ status: z.literal("conflict"), error: z.string() }),
        z.object({ status: z.literal("invalid"), error: z.string() }),
    ]);
    return id => ({
        read: defineRpc({ name: `settings.${id}.read`, input: z.object({}), output: read }),
        write: defineRpc({
            name: `settings.${id}.write`,
            input: z.object({ revision: z.string(), values: z.json() }),
            output: write,
        }),
        reset: defineRpc({
            name: `settings.${id}.reset`,
            input: z.object({ revision: z.string() }),
            output: write,
        }),
    });
})"#;

const DEFINE_SETTINGS: &str = r#"(definition => {
    if (typeof definition.id !== "string" || !/^[a-z][a-z0-9_-]*$/.test(definition.id))
        throw new Error("Invalid settings ID");
    if (definition.scope !== "host" && definition.scope !== "device")
        throw new Error("Invalid settings scope");
    if (!Number.isSafeInteger(definition.version) || definition.version < 1)
        throw new Error("Invalid settings version");
    return definition;
})"#;

// Keep the device hook's JS state in a per-instance hook slot. The
// only bridge to preferences is the host bound to this plugin installation.
const DEVICE_SETTINGS_HOOK: &str = r#"((defineSettings, useDeviceState, storage, useState, useEffect, invoke, useSettingsGeneration) => definition => {
    const { id, scope, version, schema } = defineSettings(definition);
    if (scope === "host") {
        if (!schema) throw new Error("Settings need a schema");
        const [state, setState] = useState({
            status: "loading", saving: false, saveError: null,
        });
        const applyResult = (result) => {
            if (result && result.status === "ready") {
                try {
                    setState({
                        status: "ready",
                        revision: result.revision,
                        values: schema.parse(result.values),
                        saving: false,
                        saveError: null,
                    });
                } catch (error) {
                    setState({
                        status: "invalid",
                        revision: result.revision,
                        error: String(error),
                        saving: false,
                        saveError: null,
                    });
                }
            } else {
                setState({
                    status: "invalid",
                    revision: result?.revision ?? "",
                    error: result?.error ?? "Invalid settings",
                    saving: false,
                    saveError: null,
                });
            }
        };
        const load = () => {
            invoke(`settings.${id}.read`, {}).then(applyResult, (error) => {
                setState({
                    status: "error",
                    error: String(error),
                    saving: false,
                    saveError: null,
                });
            });
        };
        // `PluginUiRuntime::notify_settings_changed` bumps this, like upstream invalidating
        // `pluginSettingsKey(id)` on `plugin_settings_changed`, so the load runs again.
        const generation = useSettingsGeneration(id);
        useEffect(() => { load(); }, [id, generation]);
        const save = async (values, revision) => {
            try {
                const parsed = schema.parse(values);
                setState({ ...state, saving: true, saveError: null });
                const result = await invoke(`settings.${id}.write`, { revision, values: parsed });
                if (result && result.status === "saved") {
                    setState({
                        status: "ready",
                        revision: result.revision,
                        values: schema.parse(result.values),
                        saving: false,
                        saveError: null,
                    });
                    return true;
                }
                setState({
                    ...state,
                    saving: false,
                    saveError: result?.error ?? "Invalid settings",
                });
                return false;
            } catch (error) {
                setState({ ...state, saving: false, saveError: String(error) });
                return false;
            }
        };
        const reset = async () => {
            try {
                setState({ ...state, saving: true, saveError: null });
                const result = await invoke(`settings.${id}.reset`, { revision: state.revision ?? "" });
                if (result && result.status === "saved") {
                    setState({
                        status: "ready",
                        revision: result.revision,
                        values: schema.parse(result.values),
                        saving: false,
                        saveError: null,
                    });
                    return true;
                }
                setState({ ...state, saving: false, saveError: result?.error ?? "Invalid settings" });
                return false;
            } catch (error) {
                setState({ ...state, saving: false, saveError: String(error) });
                return false;
            }
        };
        const reload = async () => { load(); };
        if (state.status === "ready")
            return { ...state, save, reset, reload };
        return { ...state, save, reset, reload };
    }
    const state = useDeviceState(id);
    const read = () => storage(id, "read");
    const revisionOf = raw => raw === undefined ? "missing" : JSON.stringify(raw);
    let revision;
    function persist(values, expected) {
        const parsed = schema.parse(values);
        if (revisionOf(read()) !== expected)
            throw new Error("Settings changed. Reload before saving.");
        storage(id, "write", { version, values: parsed });
        return parsed;
    }
    async function save(values, expected) {
        try {
            persist(values, expected);
            state.saveError = null;
            return true;
        } catch (error) {
            state.saveError = String(error);
            return false;
        } finally {
            storage(id, "refresh");
        }
    }
    const actions = {
        saving: false, saveError: state.saveError ?? null, save,
        reset: () => save({}, revision),
        reload: async () => { state.saveError = state.migration = null; storage(id, "refresh"); },
    };
    try {
        const raw = read();
        revision = revisionOf(raw);
        if (raw !== undefined && (!Number.isSafeInteger(raw?.version) || raw.version < 1 ||
                                  raw.values === undefined))
            throw new Error("Invalid saved settings");
        if (raw?.version > version)
            throw new Error("Update this plugin to read its newer settings");
        if (raw?.version < version) {
            if (!definition.migrate)
                throw new Error("This plugin has no migration for its saved settings");
            if (state.migration?.revision === revision && state.migration.version === version) {
                if (state.migration.error) throw state.migration.error;
                return { ...actions, status: "loading" };
            }
            const migrated = definition.migrate(raw.values, raw.version);
            if (typeof migrated?.then === "function") {
                const pending = state.migration = { revision, version };
                Promise.resolve(migrated)
                    .then(values => persist(values, revision))
                    .catch(error => { pending.error = String(error) || "Settings migration failed"; })
                    .finally(() => storage(id, "refresh"));
                return { ...actions, status: "loading" };
            }
            const values = persist(migrated, revision);
            revision = revisionOf(read());
            return { ...actions, status: "ready", revision, values };
        }
        const values = schema.parse(raw === undefined ? {} : raw.values);
        return { ...actions, status: "ready", revision, values };
    } catch (error) {
        return { ...actions, status: revision === undefined ? "error" : "invalid",
                 revision, error: String(error) };
    }
})"#;

fn settings_id(args: &[JsValue]) -> JsResult<String> {
    args.first()
        .and_then(JsValue::as_string)
        .map(|id| id.to_std_string_escaped())
        .ok_or_else(|| type_error("Invalid settings ID"))
}

fn use_device_state(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = settings_id(args)?;
    let (instance_id, scope, index) = next_hook(context)?;
    let handle = HostStateHandle::get(context)?;
    let mut host = handle.0.borrow_mut();
    if let Some(HookSlot::Settings { id: old, state }) = host
        .hooks
        .get(&hook_scope(instance_id, &scope))
        .and_then(|slots| slots.get(index))
        && old == &id
    {
        return Ok(state.clone().into());
    }
    let state = ObjectInitializer::new(context).build();
    let slot = HookSlot::Settings {
        id,
        state: state.clone(),
    };
    set_hook_slot(&mut host, instance_id, &scope, index, slot)?;
    Ok(state.into())
}

fn device_settings_storage(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = settings_id(args)?;
    let state = HostStateHandle::get(context)?;
    let host = state.0.borrow().host.clone();
    let operation = args
        .get(1)
        .and_then(JsValue::as_string)
        .map(|op| op.to_std_string_escaped());
    match operation.as_deref() {
        Some("read") => match host.read_device_settings(&id).map_err(type_error)? {
            Some(value) => JsValue::from_json(&value, context),
            None => Ok(JsValue::undefined()),
        },
        Some("write") => {
            let json = args
                .get(2)
                .ok_or_else(|| type_error("Missing settings document"))?
                .to_json(context)?
                .ok_or_else(|| type_error("Settings are not JSON-compatible"))?;
            host.write_device_settings(&id, json).map_err(type_error)?;
            Ok(JsValue::undefined())
        }
        Some("refresh") => {
            state.0.borrow_mut().mark_settings_dirty(&id);
            Ok(JsValue::undefined())
        }
        _ => Err(type_error("Invalid settings operation")),
    }
}

/// Host-scoped `useSettings` hook: the slot lets `settings_changed` find the mounted
/// instances, and the returned generation re-runs the hook's load effect when it changes.
fn use_settings_generation(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = settings_id(args)?;
    use_device_state(this, args, context)?;
    let handle = HostStateHandle::get(context)?;
    let generation = handle
        .0
        .borrow()
        .settings_generations
        .get(&id)
        .copied()
        .unwrap_or(0);
    Ok(JsValue::from(generation as f64))
}

fn settings_invoke(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let method = args
        .first()
        .and_then(JsValue::as_string)
        .ok_or_else(|| type_error("settings invoke requires a method"))?
        .to_std_string_escaped();
    let input = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    let input_json = if input.is_undefined() {
        None
    } else {
        Some(input.to_json(context)?.unwrap_or(serde_json::Value::Null))
    };
    let (promise, resolvers) = JsPromise::new_pending(context);
    let state = HostStateHandle::get(context)?;
    let (operation_id, host, commands) = {
        let mut state = state.0.borrow_mut();
        if !state.active {
            return Err(type_error("plugin client runtime is no longer active"));
        }
        let operation_id = state.allocate_operation_id();
        state.pending_operations.insert(
            operation_id,
            PendingOperation::Rpc {
                resolvers,
                output: PluginSchemaShape::Unknown,
                method: method.clone(),
            },
        );
        (operation_id, state.host.clone(), state.commands.clone())
    };
    let completion_commands = commands.clone();
    let completion = HostCompletion::new(move |result| {
        let _ = completion_commands.send(WorkerCommand::RpcCompleted {
            operation_id,
            result,
        });
    });
    host.invoke_rpc_output(
        RpcInvocation {
            operation_id,
            method,
            input: input_json,
        },
        completion,
    );
    Ok(promise.into())
}

fn init_client_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    let factory = context.eval(boa_engine::Source::from_bytes(DEVICE_SETTINGS_HOOK))?;
    let define = context.eval(boa_engine::Source::from_bytes(DEFINE_SETTINGS))?;
    let state = NativeFunction::from_copy_closure(use_device_state).to_js_function(context.realm());
    let storage =
        NativeFunction::from_copy_closure(device_settings_storage).to_js_function(context.realm());
    let use_state_fn = NativeFunction::from_copy_closure(use_state).to_js_function(context.realm());
    let use_effect_fn =
        NativeFunction::from_copy_closure(use_effect).to_js_function(context.realm());
    let invoke = NativeFunction::from_copy_closure(settings_invoke).to_js_function(context.realm());
    let generation =
        NativeFunction::from_copy_closure(use_settings_generation).to_js_function(context.realm());
    let hook = factory
        .as_callable()
        .ok_or_else(|| type_error("invalid settings hook"))?
        .call(
            &JsValue::undefined(),
            &[
                define,
                state.into(),
                storage.into(),
                use_state_fn.into(),
                use_effect_fn.into(),
                invoke.into(),
                generation.into(),
            ],
            context,
        )?;
    module.set_export(&js_string!("useSettings"), hook)?;
    for (name, function) in [
        ("useWorkspace", use_workspace as NativeCallback),
        ("useRpc", use_rpc as NativeCallback),
        ("useSubscription", use_subscription as NativeCallback),
        ("useAgent", use_agent),
        ("useProject", use_project),
        ("useTerminal", use_terminal),
        ("useWorkspaceLayout", use_workspace_layout),
        ("usePaseo", use_paseo),
        ("useTranslation", use_translation),
        ("defineTranslations", define_translations),
        ("getPaseoClient", client_get_paseo_client),
        ("openExternalUrl", client_open_external_url),
    ] {
        let function = NativeFunction::from_copy_closure(function).to_js_function(context.realm());
        module.set_export(&JsString::from(name), function.into())?;
    }
    let entities = entity_exports(context)?;
    for name in [
        "useWorkspaces",
        "useAgents",
        "useProjects",
        "useTerminals",
        "useHosts",
    ] {
        let hook = entities.get(JsString::from(name), context)?;
        module.set_export(&JsString::from(name), hook)?;
    }
    let composers = crate::composer::exports(context)?;
    for name in ["useComposer", "useComposers", "useNewWorkspace"] {
        let hook = composers.get(JsString::from(name), context)?;
        module.set_export(&JsString::from(name), hook)?;
    }
    let use_ref = NativeFunction::from_copy_closure(use_ref)
        .to_js_function(context.realm())
        .into();
    let shortcuts = crate::shortcuts::exports(use_ref, context)?;
    for name in ["useActionScope", "useActionHandler"] {
        let hook = shortcuts.get(JsString::from(name), context)?;
        module.set_export(&JsString::from(name), hook)?;
    }
    let unavailable = context.eval(boa_engine::Source::from_bytes(
        r#"(class PluginWorkspaceUnavailableError extends Error {
            constructor(message = "The workspace is not available on this client.") {
                super(message);
                this.name = "PluginWorkspaceUnavailableError";
            }
        })"#,
    ))?;
    module.set_export(&js_string!("PluginWorkspaceUnavailableError"), unavailable)?;
    let files = crate::file_panel::exports(context)?;
    for name in [
        "useTabState",
        "PluginFileConflictError",
        "PluginFileDeletedError",
        "useFileText",
        "useFileBytes",
        "useFileUrl",
    ] {
        let value = files.get(JsString::from(name), context)?;
        module.set_export(&JsString::from(name), value)?;
    }
    Ok(())
}

const CLIENT_UI_COMPONENTS: &[&str] = &[
    "Markdown",
    "SidebarRow",
    "SidebarFooterIcon",
    "SidebarSeparator",
    "ExternalLink",
    "SettingsSection",
    "SettingsGroup",
    "SettingsCard",
    "SettingsRow",
    "SettingsSelect",
    "SettingsInput",
    "SettingsAction",
    "SettingsSwitch",
    "ProviderIcon",
    "ProjectIcon",
    "Icon",
    "Modal",
    "useToast",
    "StreamedText",
    "Shortcut",
    "ScrollView",
    "FlatList",
    "copyText",
    "TextInput",
    "WorkspaceRowBadge",
    "ComposerPill",
    "Loading",
    "DocumentFrame",
    "HtmlFrame",
    "AgentChat",
    "Toggle",
    "Select",
    "Action",
    "Combobox",
];

const REACT_NATIVE_EXPORTS: &[&str] = &[
    "View",
    "Text",
    "Pressable",
    "ScrollView",
    "ActivityIndicator",
    "TextInput",
    "Modal",
    "Switch",
    "Image",
    "SafeAreaView",
    "KeyboardAvoidingView",
    "TouchableOpacity",
    "TouchableHighlight",
    "FlatList",
    "StatusBar",
    "RefreshControl",
    "Platform",
    "Linking",
    "AppState",
    "StyleSheet",
    "Dimensions",
    "useWindowDimensions",
    "useColorScheme",
    "Animated",
    "Easing",
    "PanResponder",
];

fn init_client_ui_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    let components = [
        "Markdown",
        "SidebarRow",
        "SidebarFooterIcon",
        "SidebarSeparator",
        "ExternalLink",
        "SettingsSection",
        "SettingsGroup",
        "SettingsCard",
        "SettingsRow",
        "SettingsSelect",
        "SettingsInput",
        "SettingsAction",
        "SettingsSwitch",
        "ProviderIcon",
        "ProjectIcon",
        "StreamedText",
        "Shortcut",
        "ScrollView",
        "FlatList",
        "TextInput",
        "WorkspaceRowBadge",
        "Loading",
        "DocumentFrame",
        "AgentChat",
    ];
    for name in components {
        module.set_export(&JsString::from(name), JsString::from(name).into())?;
    }
    let controls = crate::composer::exports(context)?;
    for name in ["Toggle", "Select", "Action", "Combobox"] {
        let control = controls.get(JsString::from(name), context)?;
        module.set_export(&JsString::from(name), control)?;
    }
    let html_frame = crate::html_frame::component(context)?;
    module.set_export(&js_string!("HtmlFrame"), html_frame)?;
    let factory = context.eval(boa_engine::Source::from_bytes(
        r#"((createElement, copyNative, useState, useRef, reportFailure, showToast) => {
            // The pending state and error toast around a pill's press.
            function ComposerPill({ icon, label, title, disabled = false, onPress }) {
                const pendingRef = useRef(false);
                const [pending, setPending] = useState(false);
                const failed = (error) => reportFailure(String(error?.message ?? error));
                const press = () => {
                    if (disabled || pendingRef.current) return;
                    try {
                        const result = onPress();
                        if (typeof result?.then !== "function") return;
                        pendingRef.current = true;
                        setPending(true);
                        Promise.resolve(result).catch(failed).finally(() => {
                            pendingRef.current = false;
                            setPending(false);
                        });
                    } catch (error) {
                        failed(error);
                    }
                };
                return createElement("ComposerPill", {
                    icon, label, title, pending, disabled: disabled || pending, onPress: press,
                });
            }
            function Modal(props) {
                if (props && props.open === false) return null;
                return createElement("Modal", props, props ? props.children : null);
            }
            Modal.Content = function ModalContent(props) {
                return props ? props.children : null;
            };
            // Plugin code passes it anything, so an unusable icon draws nothing.
            function Icon(props) {
                const icon = props.icon === undefined ? props.name : props.icon;
                const size = props.size ?? 24;
                const color = props.color ?? "currentColor";
                if (typeof icon === "function" || (icon && typeof icon === "object" && "$$typeof" in icon)) {
                    return createElement(icon, { size, color });
                }
                if (typeof icon === "string") return createElement("Icon", { name: icon, size, color });
                if (typeof icon?.svg === "string") return createElement("Icon", { icon: { svg: icon.svg }, size, color });
                return null;
            }
            const toast = {
                show: (message, options) => showToast(message, options?.variant, options?.durationMs),
                error: (message) => showToast(message, "error", 3200),
            };
            const useToast = () => toast;
            function copyText(text) {
                return copyNative(String(text ?? ""));
            }
            return { Modal, Icon, useToast, copyText, ComposerPill };
        })"#,
    ))?;
    let create_element =
        NativeFunction::from_copy_closure(jsx_create_element).to_js_function(context.realm());
    let copy_text =
        NativeFunction::from_copy_closure(client_copy_text).to_js_function(context.realm());
    let state_hook = NativeFunction::from_copy_closure(use_state).to_js_function(context.realm());
    let ref_hook = NativeFunction::from_copy_closure(use_ref).to_js_function(context.realm());
    let report_failure =
        NativeFunction::from_copy_closure(composer_pill_failed).to_js_function(context.realm());
    let show_toast =
        NativeFunction::from_copy_closure(client_show_toast).to_js_function(context.realm());
    let helpers = factory
        .as_callable()
        .ok_or_else(|| type_error("client UI helper factory is not callable"))?
        .call(
            &JsValue::undefined(),
            &[
                JsValue::from(create_element),
                JsValue::from(copy_text),
                JsValue::from(state_hook),
                JsValue::from(ref_hook),
                JsValue::from(report_failure),
                JsValue::from(show_toast),
            ],
            context,
        )?;
    let helpers = helpers
        .as_object()
        .ok_or_else(|| type_error("client UI helper factory did not return an object"))?;
    for name in ["Modal", "Icon", "useToast", "copyText", "ComposerPill"] {
        let value = helpers.get(JsString::from(name), context)?;
        module.set_export(&JsString::from(name), value)?;
    }
    Ok(())
}

pub(crate) fn composer_pill_failed(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let message = args
        .first()
        .and_then(JsValue::as_string)
        .map(|value| value.to_std_string_escaped())
        .unwrap_or_default();
    let handle = HostStateHandle::get(context)?;
    emit_event(
        &handle.0.borrow().shared,
        PluginUiEvent::ComposerPillFailed { message },
    );
    Ok(JsValue::undefined())
}

pub(crate) fn install_window(context: &mut Context) -> JsResult<()> {
    let window = ObjectInitializer::new(context)
        .function(
            NativeFunction::from_copy_closure(open_external_url),
            js_string!("open"),
            1,
        )
        .build();
    context.register_global_property(js_string!("window"), window, Attribute::all())
}

fn is_external_http_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || url.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('\\') {
        return false;
    }
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if host_port.starts_with('[') {
        return host_port.parse::<std::net::SocketAddrV6>().is_ok()
            || host_port
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .is_some_and(|s| s.parse::<std::net::Ipv6Addr>().is_ok());
    }
    let host = match host_port.split_once(':') {
        Some((host, port)) if port.parse::<u16>().is_ok() && !port.starts_with('+') => host,
        Some(_) => return false,
        None => host_port,
    };
    !host.is_empty() && !host.contains(['[', ']', '<', '>', '^', '|'])
}

fn client_show_toast(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = |index: usize| {
        let value = args.get(index).and_then(JsValue::as_string);
        value.map(|value| value.to_std_string_escaped())
    };
    let message = text(0).unwrap_or_default();
    if message.trim().is_empty() {
        return Ok(JsValue::undefined());
    }
    let variant = match text(1).as_deref() {
        Some("info") => ToastVariant::Info,
        Some("success") => ToastVariant::Success,
        Some("warning") => ToastVariant::Warning,
        Some("error") => ToastVariant::Error,
        _ => ToastVariant::Default,
    };
    let duration = args.get(2).and_then(JsValue::as_number);
    let duration = duration.filter(|duration| duration.is_finite());
    let host = HostStateHandle::get(context)?.0.borrow().host.clone();
    host.show_toast(PluginToast {
        message,
        variant,
        seconds: duration.unwrap_or(2200.0) / 1000.0,
    });
    Ok(JsValue::undefined())
}

fn client_copy_text(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = args
        .first()
        .and_then(JsValue::as_string)
        .map(|value| value.to_std_string_escaped())
        .unwrap_or_default();
    let host = HostStateHandle::get(context)?.0.borrow().host.clone();
    let result = host.copy_text(&text);
    let promise = match result {
        Ok(()) => JsPromise::from_result(Ok::<_, JsError>(JsValue::undefined()), context)?,
        Err(message) => {
            let error: JsError = JsNativeError::error().with_message(message).into();
            JsPromise::from_result(Err::<JsValue, JsError>(error), context)?
        }
    };
    Ok(promise.into())
}

fn mark_instances_dirty(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let ids: Vec<u64> = state.0.borrow().instances.keys().copied().collect();
    let mut state = state.0.borrow_mut();
    state.dirty_instances.extend(ids);
    Ok(JsValue::undefined())
}

fn open_external_url(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let url = args
        .first()
        .and_then(JsValue::as_string)
        .map(|s| s.to_std_string_escaped())
        .unwrap_or_default();
    if is_external_http_url(&url) {
        let handle = HostStateHandle::get(context)?;
        emit_event(
            &handle.0.borrow().shared,
            PluginUiEvent::OpenExternalUrlRequested { url },
        );
    }
    Ok(JsPromise::from_result(Ok::<_, JsError>(JsValue::undefined()), context)?.into())
}

fn init_react_native_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    let factory = context.eval(boa_engine::Source::from_bytes(
        r##"((openExternal, requestRender, createElement) => {
            // The host draws a titled dialog; `onRequestClose` is its close button.
            function Modal({ visible = true, onRequestClose, children }) {
                if (!visible) return null;
                const onOpenChange = typeof onRequestClose === "function" ? () => onRequestClose() : undefined;
                return createElement("Modal", { open: true, onOpenChange }, children);
            }
            const OS = "macos";
            const Platform = {
                OS,
                Version: "14.0",
                isPad: false,
                isTV: false,
                constants: { osVersion: "14.0", reactNativeVersion: { major: 0, minor: 81, patch: 0 } },
                select(object) {
                    if (object === null || object === undefined) return undefined;
                    if (OS in object) return object[OS];
                    if ("native" in object) return object.native;
                    if ("default" in object) return object.default;
                    return undefined;
                },
            };
            const StyleSheet = {
                create(styles) { return styles; },
                flatten(style) {
                    if (style === null || style === undefined) return {};
                    if (!Array.isArray(style)) return style;
                    return Object.assign({}, ...style.filter(Boolean).map((item) => StyleSheet.flatten(item)));
                },
                compose(a, b) { return [a, b]; },
                absoluteFillObject: { position: "absolute", left: 0, right: 0, top: 0, bottom: 0 },
                absoluteFill: { position: "absolute", left: 0, right: 0, top: 0, bottom: 0 },
                hairlineWidth: 1,
            };
            const Dimensions = {
                get(dimension) {
                    return dimension === "screen"
                        ? { width: 1000, height: 700, scale: 1, fontScale: 1 }
                        : { width: 1000, height: 700, scale: 1, fontScale: 1 };
                },
                addEventListener() { return { remove() {} }; },
                removeEventListener() {},
            };
            const Linking = {
                openURL(url) {
                    if (typeof openExternal === "function") return openExternal(url);
                    return Promise.resolve();
                },
                canOpenURL() { return Promise.resolve(true); },
                getInitialURL() { return Promise.resolve(null); },
                addEventListener() { return { remove() {} }; },
                removeEventListener() {},
            };
            const AppState = {
                currentState: "active",
                isAvailable: true,
                addEventListener() { return { remove() {} }; },
            };
            function parseColor(value) {
                if (typeof value !== "string") return null;
                const text = value.trim();
                const hex = /^#([0-9a-f]{3}|[0-9a-f]{6}|[0-9a-f]{8})$/i.exec(text)?.[1];
                if (hex) {
                    const full = hex.length === 3 ? [...hex].map((digit) => digit + digit).join("") : hex;
                    const channels = [0, 2, 4].map((at) => parseInt(full.slice(at, at + 2), 16));
                    const alpha = full.length === 8 ? parseInt(full.slice(6, 8), 16) / 255 : 1;
                    return [channels[0], channels[1], channels[2], alpha];
                }
                const match = /^rgba?\(([^)]+)\)$/i.exec(text);
                if (!match) return null;
                const parts = match[1].split(/[,\s/]+/).filter(Boolean);
                if (parts.length < 3) return null;
                const channel = (part) => part.endsWith("%") ? Number.parseFloat(part) * 2.55 : Number.parseFloat(part);
                const alpha = parts[3] === undefined ? 1 : parts[3].endsWith("%") ? Number.parseFloat(parts[3]) / 100 : Number.parseFloat(parts[3]);
                const rgba = [channel(parts[0]), channel(parts[1]), channel(parts[2]), alpha];
                return rgba.every((n) => Number.isFinite(n)) ? rgba : null;
            }
            function interpolateValue(value, config) {
                if (!config || typeof value !== "number") return value;
                const input = Array.isArray(config.inputRange) ? config.inputRange : [0, 1];
                const output = Array.isArray(config.outputRange) ? config.outputRange : [0, 1];
                if (input.length < 2 || output.length < 2) return value;
                const clamped = Math.min(Math.max(value, input[0]), input[input.length - 1]);
                let index = 0;
                while (index < input.length - 2 && clamped > input[index + 1]) index += 1;
                const start = input[index];
                const end = input[index + 1];
                const ratio = end === start ? 0 : (clamped - start) / (end - start);
                const from = output[index];
                const to = output[index + 1];
                if (typeof from === "number" && typeof to === "number")
                    return from + (to - from) * ratio;
                const fromColor = parseColor(from);
                const toColor = parseColor(to);
                if (fromColor && toColor) {
                    const mix = fromColor.map((channel, at) => channel + (toColor[at] - channel) * ratio);
                    return "rgba(" + Math.round(mix[0]) + ", " + Math.round(mix[1]) + ", " + Math.round(mix[2]) + ", " + mix[3] + ")";
                }
                return ratio < 0.5 ? from : to;
            }
            class AnimatedValue {
                constructor(value) {
                    this._value = typeof value === "number" ? value : 0;
                    this._listeners = [];
                    this._id = 1;
                    this._styles = [];
                }
                get value() { return this._value; }
                // Styles hold plain numbers, so the value writes itself into the ones it drives.
                _style(key) {
                    const style = { [key]: this._value };
                    this._styles.push([style, key]);
                    return style;
                }
                setValue(value) {
                    this._value = value;
                    for (const [style, key] of this._styles) style[key] = value;
                    for (const entry of this._listeners.slice()) {
                        try { entry.listener({ value }); } catch {}
                    }
                }
                interpolate(config) { return interpolateValue(this._value, config); }
                addListener(listener) {
                    const id = this._id++;
                    this._listeners.push({ id, listener });
                    return id;
                }
                removeListener(id) {
                    this._listeners = this._listeners.filter((entry) => entry.id !== id);
                }
                removeAllListeners() { this._listeners = []; }
                stopAnimation(callback) { if (typeof callback === "function") callback(this._value); }
                resetAnimation(callback) { if (typeof callback === "function") callback(this._value); }
                extractOffset() {}
                flattenOffset() {}
            }
            class AnimatedValueXY {
                constructor(value) {
                    const { x, y } = value || { x: 0, y: 0 };
                    this.x = x instanceof AnimatedValue ? x : new AnimatedValue(x);
                    this.y = y instanceof AnimatedValue ? y : new AnimatedValue(y);
                    this._listeners = new Map();
                    this._id = 1;
                }
                __getValue() { return { x: this.x.value, y: this.y.value }; }
                setValue(value) {
                    this.x.setValue(value.x);
                    this.y.setValue(value.y);
                }
                addListener(listener) {
                    const joint = () => listener(this.__getValue());
                    const id = String(this._id++);
                    this._listeners.set(id, [this.x.addListener(joint), this.y.addListener(joint)]);
                    return id;
                }
                removeListener(id) {
                    const [x, y] = this._listeners.get(id) || [];
                    this.x.removeListener(x);
                    this.y.removeListener(y);
                    this._listeners.delete(id);
                }
                removeAllListeners() {
                    this.x.removeAllListeners();
                    this.y.removeAllListeners();
                    this._listeners.clear();
                }
                stopAnimation(callback) { if (typeof callback === "function") callback(this.__getValue()); }
                resetAnimation(callback) { this.stopAnimation(callback); }
                getTranslateTransform() {
                    this._transform ??= [this.x._style("translateX"), this.y._style("translateY")];
                    return this._transform;
                }
            }
            // The desktop reports a view's own pointer gesture: "down", "move", "up" and "cancel"
            // in window points. One responder claims it, as nothing else competes for it.
            // The one pointer's gesture outlives a responder that a render creates anew.
            const gesture = {
                stateID: 0, moveX: 0, moveY: 0, x0: 0, y0: 0, dx: 0, dy: 0, vx: 0, vy: 0,
                numberActiveTouches: 0,
            };
            let active = false;
            let last = 0;
            const PanResponder = {
                create(config) {
                    const onPanGesture = ({ gesture: phase, x, y, localX, localY }) => {
                        const now = Date.now();
                        const nativeEvent = {
                            pageX: x, pageY: y, locationX: localX, locationY: localY,
                            timestamp: now, touches: [], changedTouches: [],
                        };
                        const event = { nativeEvent, preventDefault() {}, stopPropagation() {}, persist() {} };
                        const ask = (name) => typeof config[name] === "function" && !!config[name](event, gesture);
                        const tell = (name) => { if (typeof config[name] === "function") config[name](event, gesture); };
                        const start = () => Object.assign(gesture, { x0: x, y0: y, dx: 0, dy: 0, vx: 0, vy: 0 });
                        const grant = () => {
                            active = true;
                            start();
                            tell("onPanResponderGrant");
                        };
                        if (phase === "down") {
                            active = false;
                            start();
                            Object.assign(gesture, {
                                stateID: Math.random(), moveX: x, moveY: y, numberActiveTouches: 1,
                            });
                            if (ask("onStartShouldSetPanResponderCapture") || ask("onStartShouldSetPanResponder")) {
                                grant();
                                tell("onPanResponderStart");
                            }
                        } else if (phase === "move") {
                            const elapsed = Math.max(now - last, 1);
                            const [dx, dy] = [x - gesture.x0, y - gesture.y0];
                            Object.assign(gesture, {
                                moveX: x, moveY: y, dx, dy,
                                vx: (dx - gesture.dx) / elapsed, vy: (dy - gesture.dy) / elapsed,
                            });
                            if (active) tell("onPanResponderMove");
                            else if (ask("onMoveShouldSetPanResponderCapture") || ask("onMoveShouldSetPanResponder")) grant();
                        } else {
                            gesture.numberActiveTouches = 0;
                            if (active) {
                                active = false;
                                tell("onPanResponderEnd");
                                tell(phase === "up" ? "onPanResponderRelease" : "onPanResponderTerminate");
                            }
                        }
                        last = now;
                        requestRender();
                    };
                    return { panHandlers: { onPanGesture }, getInteractionHandle: () => null };
                },
            };
            const setAnimated = (mapping, value) => {
                if (mapping instanceof AnimatedValue) {
                    if (typeof value === "number") mapping.setValue(value);
                } else if (mapping && typeof mapping === "object") {
                    for (const key of Object.keys(mapping)) setAnimated(mapping[key], value?.[key]);
                }
            };
            function runAnimation(value, config) {
                if (value instanceof AnimatedValue && config && typeof config.toValue === "number") {
                    value.setValue(config.toValue);
                    if (typeof requestRender === "function") requestRender();
                }
            }
            const Animated = {
                Value: AnimatedValue,
                ValueXY: AnimatedValueXY,
                timing(value, config) {
                    let stopped = false;
                    return {
                        start(callback) {
                            if (stopped) return;
                            const run = () => {
                                if (stopped) return;
                                runAnimation(value, config);
                                if (typeof callback === "function") callback({ finished: true });
                            };
                            if (typeof setTimeout === "function") setTimeout(run, 0);
                            else run();
                        },
                        stop() { stopped = true; },
                        reset() { stopped = true; },
                    };
                },
                spring(value, config) { return Animated.timing(value, config); },
                decay(value, config) { return Animated.timing(value, config); },
                delay(milliseconds) {
                    return {
                        start(callback) {
                            if (typeof setTimeout === "function")
                                setTimeout(() => callback && callback({ finished: true }), milliseconds || 0);
                            else if (callback) callback({ finished: true });
                        },
                        stop() {},
                    };
                },
                sequence(animations) {
                    return {
                        start(callback) {
                            for (const animation of animations || []) animation && animation.start && animation.start();
                            if (callback) callback({ finished: true });
                        },
                        stop() { for (const animation of animations || []) animation && animation.stop && animation.stop(); },
                    };
                },
                parallel(animations) {
                    return {
                        start(callback) {
                            for (const animation of animations || []) animation && animation.start && animation.start();
                            if (callback) callback({ finished: true });
                        },
                        stop() { for (const animation of animations || []) animation && animation.stop && animation.stop(); },
                    };
                },
                loop(animation) {
                    return {
                        start(callback) {
                            if (animation && animation.start) animation.start();
                            if (callback) callback({ finished: false });
                        },
                        stop() { if (animation && animation.stop) animation.stop(); },
                    };
                },
                event(mappings, config) {
                    return (...args) => {
                        setAnimated(mappings, args);
                        if (typeof config?.listener === "function") config.listener(...args);
                    };
                },
                add(value, animation) { return { start(cb) { animation.start(cb); }, stop() { animation.stop(); } }; },
                divide(value, animation) { return animation; },
                multiply(value, animation) { return animation; },
                subtract(value, animation) { return animation; },
                modulo(value, animation) { return animation; },
                diffClamp(value, min, max) {
                    return { __getValue() { return Math.min(Math.max(value.value, min), max); }, interpolate(c) { return interpolateValue(this.__getValue(), c); } };
                },
                View: "View",
                Text: "Text",
                Image: "Image",
                ScrollView: "ScrollView",
                FlatList: "FlatList",
                createAnimatedComponent(component) { return component; },
            };
            const identity = (value) => value;
            const Easing = {
                linear: identity,
                ease: identity,
                quad: (t) => t * t,
                cubic: (t) => t * t * t,
                poly: (n) => (t) => Math.pow(t, n),
                sin: (t) => 1 - Math.cos((t * Math.PI) / 2),
                circle: (t) => 1 - Math.sqrt(1 - t * t),
                exp: (t) => Math.pow(2, 10 * (t - 1)),
                elastic(bounciness) { return (t) => t; },
                back(s) { return (t) => t; },
                bounce: identity,
                bezier() { return identity; },
                in(easing) { return easing; },
                out(easing) { return (t) => 1 - easing(1 - t); },
                inOut(easing) {
                    return (t) => t < 0.5 ? easing(t * 2) / 2 : 1 - easing((1 - t) * 2) / 2;
                },
                step0: (t) => t > 0 ? 1 : 0,
                step1: (t) => t >= 1 ? 1 : 0,
            };
            function useWindowDimensions() { return Dimensions.get("window"); }
            function useColorScheme() { return "light"; }
            return {
                View: "View",
                Text: "Text",
                Pressable: "Pressable",
                ScrollView: "ScrollView",
                ActivityIndicator: "ActivityIndicator",
                TextInput: "TextInput",
                Modal,
                Switch: "Switch",
                Image: "Image",
                SafeAreaView: "SafeAreaView",
                KeyboardAvoidingView: "KeyboardAvoidingView",
                TouchableOpacity: "TouchableOpacity",
                TouchableHighlight: "TouchableHighlight",
                FlatList: "FlatList",
                StatusBar: "StatusBar",
                RefreshControl: "RefreshControl",
                Platform,
                Linking,
                AppState,
                StyleSheet,
                Dimensions,
                useWindowDimensions,
                useColorScheme,
                Animated,
                Easing,
                PanResponder,
            };
        })"##,
    ))?;
    let open_external =
        NativeFunction::from_copy_closure(open_external_url).to_js_function(context.realm());
    let mark_dirty =
        NativeFunction::from_copy_closure(mark_instances_dirty).to_js_function(context.realm());
    let create_element =
        NativeFunction::from_copy_closure(jsx_create_element).to_js_function(context.realm());
    let exports = factory
        .as_callable()
        .ok_or_else(|| type_error("react-native factory is not callable"))?
        .call(
            &JsValue::undefined(),
            &[
                JsValue::from(open_external),
                JsValue::from(mark_dirty),
                JsValue::from(create_element),
            ],
            context,
        )?;
    let exports = exports
        .as_object()
        .ok_or_else(|| type_error("react-native factory did not return an object"))?;
    for &name in REACT_NATIVE_EXPORTS {
        let value = exports.get(JsString::from(name), context)?;
        module.set_export(&JsString::from(name), value)?;
    }
    Ok(())
}

fn init_react_query_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    let function = NativeFunction::from_copy_closure(use_mutation).to_js_function(context.realm());
    module.set_export(&js_string!("useMutation"), function.into())?;
    let hooks = [use_reducer as NativeCallback, use_ref, use_effect].map(|hook| {
        JsValue::from(NativeFunction::from_copy_closure(hook).to_js_function(context.realm()))
    });
    let factory = context.eval(boa_engine::Source::from_bytes(include_str!(
        "react_query.js"
    )))?;
    let exports = factory
        .as_callable()
        .ok_or_else(|| type_error("react-query factory is not callable"))?
        .call(&JsValue::undefined(), &hooks, context)?
        .as_object()
        .ok_or_else(|| type_error("react-query factory did not return an object"))?;
    for name in ["useQuery", "useQueryClient"] {
        let value = exports.get(JsString::from(name), context)?;
        module.set_export(&JsString::from(name), value)?;
    }
    Ok(())
}

const REACT_EXPORTS: &[&str] = &[
    "useState",
    "useReducer",
    "useMemo",
    "useCallback",
    "useRef",
    "useEffect",
    "useLayoutEffect",
    "useContext",
    "createContext",
    "createElement",
    "Fragment",
    "memo",
    "forwardRef",
    "useId",
    "useSyncExternalStore",
    "useImperativeHandle",
    "useDebugValue",
    "useTransition",
    "useDeferredValue",
    "isValidElement",
    "cloneElement",
    "Children",
    "default",
];

fn init_react_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    let react = JsObject::with_object_proto(context.intrinsics());
    for (name, function) in [
        ("useState", use_state as NativeCallback),
        ("useReducer", use_reducer as NativeCallback),
        ("useMemo", use_memo as NativeCallback),
        ("useCallback", use_callback as NativeCallback),
        ("useRef", use_ref as NativeCallback),
        ("useEffect", use_effect as NativeCallback),
        ("useLayoutEffect", use_layout_effect as NativeCallback),
        ("useContext", use_context as NativeCallback),
        ("createContext", create_context as NativeCallback),
        ("createElement", jsx_create_element as NativeCallback),
    ] {
        let function = NativeFunction::from_copy_closure(function).to_js_function(context.realm());
        module.set_export(&JsString::from(name), JsValue::from(function.clone()))?;
        react.create_data_property_or_throw(
            JsString::from(name),
            JsValue::from(function),
            context,
        )?;
    }
    let helpers = context.eval(boa_engine::Source::from_bytes(
        r#"((Fragment, useReducer, useRef, useEffect, useLayoutEffect) => {
            function memo(Component, compare) {
                if (typeof Component !== "function")
                    throw new TypeError("memo expects a component function");
                return { $$typeof: "paseo.react.memo", type: Component, compare };
            }
            function forwardRef(render) {
                if (typeof render !== "function")
                    throw new TypeError("forwardRef expects a render function");
                return { $$typeof: "paseo.react.forwardRef", render };
            }
            function useId() {
                return "paseo-" + Math.random().toString(36).slice(2);
            }
            function useSyncExternalStore(subscribe, getSnapshot) {
                const [, render] = useReducer((count) => count + 1, 0);
                const value = getSnapshot();
                const latest = useRef(null);
                latest.current = { value, getSnapshot };
                useEffect(() => {
                    const check = () => {
                        const { value, getSnapshot } = latest.current;
                        if (!Object.is(getSnapshot(), value)) render();
                    };
                    const unsubscribe = subscribe(check);
                    // The store may have changed between the render and this effect.
                    check();
                    return unsubscribe;
                }, [subscribe]);
                return value;
            }
            function useImperativeHandle(ref, create, deps) {
                useLayoutEffect(() => {
                    const value = create();
                    if (typeof ref === "function") {
                        const cleanup = ref(value);
                        return typeof cleanup === "function" ? cleanup : () => ref(null);
                    }
                    if (!ref) return undefined;
                    ref.current = value;
                    return () => { ref.current = null; };
                }, deps && [...deps, ref]);
            }
            function useDebugValue() {}
            function useTransition() {
                return [false, (callback) => { if (typeof callback === "function") callback(); }];
            }
            function useDeferredValue(value) { return value; }
            function isValidElement(value) {
                return !!(value && typeof value === "object" && "type" in value && "props" in value);
            }
            function cloneElement(element, props, ...children) {
                if (!isValidElement(element)) return element;
                const next = { ...(element.props || {}), ...(props || {}) };
                if (children.length === 1) next.children = children[0];
                else if (children.length > 1) next.children = children;
                return { ...element, props: next };
            }
            return {
                Fragment, memo, forwardRef, useId, useSyncExternalStore,
                useImperativeHandle, useDebugValue, useTransition,
                useDeferredValue, isValidElement, cloneElement,
                Children: {
                    toArray(value) {
                        if (value === null || value === undefined) return [];
                        return Array.isArray(value) ? value.flat(Infinity) : [value];
                    },
                    map(value, fn) { return this.toArray(value).map(fn); },
                    forEach(value, fn) { this.toArray(value).forEach(fn); },
                    count(value) { return this.toArray(value).length; },
                    only(value) {
                        const items = this.toArray(value).filter((item) => item !== null && item !== undefined && item !== false);
                        if (items.length !== 1) throw new Error("Children.only expected one child");
                        return items[0];
                    },
                },
            };
        })"#,
    ))?;
    let fragment = JsSymbol::new(Some(js_string!("Paseo JSX Fragment")))
        .ok_or_else(|| type_error("failed to create the JSX fragment symbol"))?;
    let mut arguments = vec![JsValue::from(fragment.clone())];
    for name in ["useReducer", "useRef", "useEffect", "useLayoutEffect"] {
        arguments.push(react.get(JsString::from(name), context)?);
    }
    let helpers = helpers.as_callable().expect("react helpers factory").call(
        &JsValue::undefined(),
        &arguments,
        context,
    )?;
    let helpers_object = helpers
        .as_object()
        .ok_or_else(|| type_error("react helpers factory did not return an object"))?;
    module.set_export(&js_string!("Fragment"), JsValue::from(fragment.clone()))?;
    react.create_data_property_or_throw(
        js_string!("Fragment"),
        JsValue::from(fragment),
        context,
    )?;
    for key in helpers_object.own_property_keys(context)? {
        let PropertyKey::String(name) = &key else {
            continue;
        };
        let value = helpers_object.get(key.clone(), context)?;
        module.set_export(name, value.clone())?;
        react.create_data_property_or_throw(key, value, context)?;
    }
    module.set_export(&js_string!("default"), JsValue::from(react))?;
    Ok(())
}

const ZOD_EXPORTS: &[(&str, NativeCallback)] = &[
    ("object", z_object),
    ("strictObject", z_strict_object),
    ("array", z_array),
    ("enum", z_enum),
    ("literal", z_literal),
    ("number", z_number),
    ("string", z_string),
    ("boolean", z_boolean),
    ("null", z_null),
    ("void", z_void),
    ("unknown", z_unknown),
    ("any", z_unknown),
    ("instanceof", z_instanceof),
    ("union", z_union),
    ("discriminatedUnion", z_discriminated_union),
    ("record", z_record),
    ("partialRecord", z_partial_record),
    ("tuple", z_tuple),
    ("preprocess", z_preprocess),
    ("lazy", z_lazy),
    ("custom", z_custom),
    ("coerce", z_coerce),
    ("iso", z_iso),
    ("email", z_email),
    ("url", z_url_factory),
    ("uuid", z_uuid),
    ("int", z_int_factory),
    ("json", z_json),
];

fn create_zod(context: &mut Context) -> JsResult<JsObject> {
    let z = JsObject::with_object_proto(context.intrinsics());
    let factory = context.eval(boa_engine::Source::from_bytes(include_str!(
        "../../plugin-runtime/src/refinements.js"
    )))?;
    let wrap = factory.as_callable().expect("zod refinement factory");
    for &(name, function) in ZOD_EXPORTS {
        let function = NativeFunction::from_copy_closure(function).to_js_function(context.realm());
        let function = wrap.call(
            &JsValue::undefined(),
            &[JsString::from(name).into(), function.into()],
            context,
        )?;
        z.create_data_property_or_throw(JsString::from(name), function, context)?;
    }
    Ok(z)
}

fn init_zod_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    let z = create_zod(context)?;
    for &(name, _) in ZOD_EXPORTS {
        let function = z.get(JsString::from(name), context)?;
        module.set_export(&JsString::from(name), function)?;
    }
    module.set_export(&js_string!("z"), z.clone().into())?;
    module.set_export(&js_string!("default"), z.into())?;
    Ok(())
}

fn init_jsx_runtime_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    for (name, function) in [
        ("createElement", jsx_create_element as NativeCallback),
        ("jsx", jsx_automatic as NativeCallback),
        ("jsxs", jsx_automatic as NativeCallback),
    ] {
        let function = NativeFunction::from_copy_closure(function).to_js_function(context.realm());
        module.set_export(&JsString::from(name), function.into())?;
    }
    let fragment = JsSymbol::new(Some(js_string!("Paseo JSX Fragment")))
        .ok_or_else(|| type_error("failed to create the JSX fragment symbol"))?;
    module.set_export(&js_string!("Fragment"), fragment.into())?;
    Ok(())
}

// ---- zod subset ---------------------------------------------------------

fn zod_schema_object(this: &JsValue, _context: &mut Context) -> JsResult<JsObject> {
    let object = this
        .as_object()
        .ok_or_else(|| type_error("expected schema"))?;
    if object.downcast_ref::<ZodSchemaData>().is_none() {
        return Err(type_error("expected schema"));
    }
    Ok(object)
}

fn zod_schema_kind(this: &JsValue, _context: &mut Context) -> JsResult<ZodSchemaKind> {
    let object = this
        .as_object()
        .ok_or_else(|| type_error("expected schema"))?;
    object
        .downcast_ref::<ZodSchemaData>()
        .map(|data| data.kind.clone())
        .ok_or_else(|| type_error("expected schema"))
}

fn zod_parse_fn(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    parse_zod_input(this, args, context).map(|(normalized, _)| normalized)
}

fn create_zod_schema(kind: ZodSchemaKind, context: &mut Context) -> JsObject {
    let mut schema = ObjectInitializer::with_native_data(ZodSchemaData { kind }, context);
    schema.function(
        NativeFunction::from_copy_closure(z_json_schema),
        js_string!("toJSONSchema"),
        0,
    );
    schema.function(
        NativeFunction::from_copy_closure(|this, _, ctx| {
            let kind = zod_schema_kind(this, ctx)?;
            Ok(create_zod_schema(kind, ctx).into())
        }),
        js_string!("_clone"),
        0,
    );
    schema.function(
        NativeFunction::from_copy_closure(z_describe),
        js_string!("describe"),
        1,
    );
    schema.function(
        NativeFunction::from_copy_closure(|this, _, ctx| {
            let kind = zod_schema_kind(this, ctx)?;
            Ok(create_zod_schema(kind, ctx).into())
        }),
        js_string!("refine"),
        2,
    );
    schema.function(
        NativeFunction::from_copy_closure(z_meta),
        js_string!("meta"),
        1,
    );
    schema.function(
        NativeFunction::from_copy_closure(z_meta),
        js_string!("brand"),
        1,
    );
    schema.function(
        NativeFunction::from_copy_closure(|this, _, ctx| {
            let kind = zod_schema_kind(this, ctx)?;
            Ok(create_zod_schema(kind, ctx).into())
        }),
        js_string!("readonly"),
        0,
    );
    for (name, function, length) in [
        ("min", z_bound as NativeCallback, 1usize),
        ("max", z_bound_max, 1),
        ("length", z_length, 1),
        ("nonempty", z_nonempty, 0),
        ("int", z_int, 0),
        ("positive", z_positive, 0),
        ("nonnegative", z_nonnegative, 0),
        ("negative", z_negative, 0),
        ("finite", z_finite, 0),
        ("multipleOf", z_multiple_of, 1),
        ("trim", z_trim, 0),
        ("toLowerCase", z_lowercase, 0),
        ("toUpperCase", z_uppercase, 0),
        ("email", z_email_method, 0),
        ("url", z_url_method, 0),
        ("uuid", z_uuid_method, 0),
        ("regex", z_regex, 2),
        ("startsWith", z_starts_with, 1),
        ("endsWith", z_ends_with, 1),
        ("includes", z_includes, 1),
        ("default", z_default, 1),
        // A default already runs through the inner schema here, as Zod's `prefault` does.
        ("prefault", z_default, 1),
        ("catch", z_catch, 1),
        ("optional", z_optional, 0),
        ("nullable", z_nullable, 0),
        ("nullish", z_nullish, 0),
        ("strict", z_strict, 0),
        ("passthrough", z_passthrough, 0),
        ("strip", z_strip, 0),
        ("extend", z_extend, 1),
        ("merge", z_merge, 1),
        ("pick", z_pick, 1),
        ("omit", z_omit, 1),
        ("partial", z_partial, 0),
        ("required", z_required, 0),
    ] {
        schema.function(
            NativeFunction::from_copy_closure(function),
            JsString::from(name),
            length,
        );
    }
    schema.function(
        NativeFunction::from_copy_closure(zod_parse_fn),
        js_string!("parse"),
        1,
    );
    schema.function(
        NativeFunction::from_copy_closure(zod_safe_parse),
        js_string!("safeParse"),
        1,
    );
    schema.function(
        NativeFunction::from_copy_closure(zod_parse_async),
        js_string!("parseAsync"),
        1,
    );
    schema.build()
}

fn z_json_schema(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = schema_shape_from_value(this).map_err(type_error)?;
    let schema = shape.to_primitive();
    // Reuse the server runtime's JSON Schema conversion through a temporary module shape.
    let value = serde_json::to_value(&schema).map_err(|error| type_error(error.to_string()))?;
    let _ = value;
    let json = runtime_input_schema(&schema);
    JsValue::from_json(&json, context)
}

fn runtime_input_schema(shape: &paseo_plugin_runtime::PluginSchemaShape) -> serde_json::Value {
    // The server schema's input_schema is crate-private; construct the same
    // public shape via a round-trip validation schema object.
    let mut schema = runtime_schema_node(shape);
    schema["$schema"] = serde_json::json!("http://json-schema.org/draft-07/schema#");
    schema
}

fn runtime_schema_node(shape: &paseo_plugin_runtime::PluginSchemaShape) -> serde_json::Value {
    use paseo_plugin_runtime::PluginSchemaShape as S;
    match shape {
        S::Optional { inner } => runtime_schema_node(inner),
        S::Nullable { inner } => {
            serde_json::json!({"anyOf":[runtime_schema_node(inner), {"type":"null"}]})
        }
        S::Described { inner, description } => {
            let mut schema = runtime_schema_node(inner);
            schema["description"] = serde_json::json!(description);
            schema
        }
        S::Bounded { inner, min, max } => {
            let mut schema = runtime_schema_node(inner);
            let kind = schema["type"].as_str().unwrap_or_default().to_owned();
            if let Some(min) = min {
                schema[match kind.as_str() {
                    "string" => "minLength",
                    "array" => "minItems",
                    _ => "minimum",
                }] = serde_json::json!(min);
            }
            if let Some(max) = max {
                schema[match kind.as_str() {
                    "string" => "maxLength",
                    "array" => "maxItems",
                    _ => "maximum",
                }] = serde_json::json!(max);
            }
            schema
        }
        S::Number => serde_json::json!({"type":"number"}),
        S::Integer => serde_json::json!({"type":"integer"}),
        S::String => serde_json::json!({"type":"string"}),
        S::Boolean => serde_json::json!({"type":"boolean"}),
        S::Null => serde_json::json!({"type":"null"}),
        S::Unknown | S::Void | S::Uint8Array => serde_json::json!({}),
        S::Array { items } => {
            serde_json::json!({"type":"array","items":runtime_schema_node(items)})
        }
        S::Enum { values } => serde_json::json!({"type":"string","enum":values}),
        S::Literal { value } => serde_json::json!({"const":value}),
        S::Union { options } => {
            serde_json::json!({"anyOf":options.iter().map(runtime_schema_node).collect::<Vec<_>>()})
        }
        S::Object { fields } => runtime_object_node(fields),
        S::StrictObject { fields } => {
            let mut schema = runtime_object_node(fields);
            schema["additionalProperties"] = serde_json::json!(false);
            schema
        }
        S::PassthroughObject { fields } => runtime_object_node(fields),
        S::Default { inner, value } => {
            let mut schema = runtime_schema_node(inner);
            schema["default"] = value.clone();
            schema
        }
        S::Catch { inner, .. } | S::Coerce { inner } => runtime_schema_node(inner),
        S::Record { value, .. } => {
            serde_json::json!({"type":"object","additionalProperties":runtime_schema_node(value)})
        }
        S::Tuple { items } => {
            serde_json::json!({"type":"array","items":items.iter().map(runtime_schema_node).collect::<Vec<_>>()})
        }
        S::Trimmed { inner } | S::Lowercase { inner } | S::Uppercase { inner } => {
            runtime_schema_node(inner)
        }
        S::StringFormat { inner, format } => {
            let mut schema = runtime_schema_node(inner);
            match format {
                paseo_plugin_runtime::StringFormat::Email => {
                    schema["format"] = serde_json::json!("email")
                }
                paseo_plugin_runtime::StringFormat::Url => {
                    schema["format"] = serde_json::json!("uri")
                }
                paseo_plugin_runtime::StringFormat::Uuid => {
                    schema["format"] = serde_json::json!("uuid")
                }
                paseo_plugin_runtime::StringFormat::DateTime => {
                    schema["format"] = serde_json::json!("date-time")
                }
                paseo_plugin_runtime::StringFormat::Date => {
                    schema["format"] = serde_json::json!("date")
                }
                paseo_plugin_runtime::StringFormat::Time => {
                    schema["format"] = serde_json::json!("time")
                }
                paseo_plugin_runtime::StringFormat::Regex { pattern } => {
                    schema["pattern"] = serde_json::json!(pattern)
                }
                paseo_plugin_runtime::StringFormat::StartsWith { prefix } => {
                    schema["pattern"] = serde_json::json!(format!("^{}", regex_escape(prefix)))
                }
                paseo_plugin_runtime::StringFormat::EndsWith { suffix } => {
                    schema["pattern"] = serde_json::json!(format!("{}$", regex_escape(suffix)))
                }
                paseo_plugin_runtime::StringFormat::Includes { substring } => {
                    schema["pattern"] = serde_json::json!(regex_escape(substring))
                }
            }
            schema
        }
        S::Positive { inner } => {
            let mut s = runtime_schema_node(inner);
            s["exclusiveMinimum"] = serde_json::json!(0);
            s
        }
        S::Nonnegative { inner } => {
            let mut s = runtime_schema_node(inner);
            s["minimum"] = serde_json::json!(0);
            s
        }
        S::Negative { inner } => {
            let mut s = runtime_schema_node(inner);
            s["exclusiveMaximum"] = serde_json::json!(0);
            s
        }
        S::Finite { inner } => runtime_schema_node(inner),
        S::MultipleOf { inner, value } => {
            let mut s = runtime_schema_node(inner);
            s["multipleOf"] = serde_json::json!(value);
            s
        }
    }
}

fn regex_escape(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if "\\.^$|?*+()[]{}".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn runtime_object_node(
    fields: &BTreeMap<String, paseo_plugin_runtime::PluginSchemaShape>,
) -> serde_json::Value {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    for (name, field) in fields {
        properties.insert(name.clone(), runtime_schema_node(field));
        let accepts_undefined = matches!(
            field,
            paseo_plugin_runtime::PluginSchemaShape::Optional { .. }
                | paseo_plugin_runtime::PluginSchemaShape::Unknown
                | paseo_plugin_runtime::PluginSchemaShape::Void
                | paseo_plugin_runtime::PluginSchemaShape::Default { .. }
                | paseo_plugin_runtime::PluginSchemaShape::Catch { .. }
        );
        if !accepts_undefined {
            required.push(name);
        }
    }
    let mut schema = serde_json::json!({"type":"object","properties":properties});
    if !required.is_empty() {
        schema["required"] = serde_json::json!(required);
    }
    schema
}

fn z_meta(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = zod_schema_kind(this, context)?;
    Ok(create_zod_schema(kind, context).into())
}

fn z_describe(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let description = args
        .first()
        .and_then(JsValue::as_string)
        .ok_or_else(|| type_error("describe expects a string"))?
        .to_std_string_escaped();
    let inner = zod_schema_object(this, context)?;
    Ok(create_zod_schema(ZodSchemaKind::Described(inner, description), context).into())
}

fn z_bound(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let bound = args
        .first()
        .and_then(JsValue::as_number)
        .filter(|n| n.is_finite())
        .ok_or_else(|| type_error("expected a finite bound"))?;
    let inner = zod_schema_object(this, context)?;
    let n = if bound.fract() == 0.0 && bound.abs() <= 9_007_199_254_740_991.0 {
        serde_json::Number::from(bound as i64)
    } else {
        serde_json::Number::from_f64(bound).ok_or_else(|| type_error("invalid bound"))?
    };
    Ok(create_zod_schema(ZodSchemaKind::Bounded(inner, Some(n), None), context).into())
}
fn z_bound_max(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let bound = args
        .first()
        .and_then(JsValue::as_number)
        .filter(|n| n.is_finite())
        .ok_or_else(|| type_error("expected a finite bound"))?;
    let inner = zod_schema_object(this, context)?;
    let n = if bound.fract() == 0.0 && bound.abs() <= 9_007_199_254_740_991.0 {
        serde_json::Number::from(bound as i64)
    } else {
        serde_json::Number::from_f64(bound).ok_or_else(|| type_error("invalid bound"))?
    };
    Ok(create_zod_schema(ZodSchemaKind::Bounded(inner, None, Some(n)), context).into())
}
fn z_length(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let length = args
        .first()
        .and_then(JsValue::as_number)
        .filter(|n| n.is_finite() && *n >= 0.0 && n.fract() == 0.0)
        .ok_or_else(|| type_error("expected a nonnegative integer length"))?;
    let inner = zod_schema_object(this, context)?;
    let n = serde_json::Number::from(length as i64);
    Ok(create_zod_schema(
        ZodSchemaKind::Bounded(inner, Some(n.clone()), Some(n)),
        context,
    )
    .into())
}
fn z_nonempty(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let inner = zod_schema_object(this, context)?;
    Ok(create_zod_schema(
        ZodSchemaKind::Bounded(inner, Some(serde_json::Number::from(1)), None),
        context,
    )
    .into())
}

fn wrap_kind(
    this: &JsValue,
    context: &mut Context,
    build: impl FnOnce(JsObject) -> ZodSchemaKind,
) -> JsResult<JsValue> {
    let inner = zod_schema_object(this, context)?;
    Ok(create_zod_schema(build(inner), context).into())
}
fn z_positive(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    wrap_kind(this, context, ZodSchemaKind::Positive)
}
fn z_nonnegative(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    wrap_kind(this, context, ZodSchemaKind::Nonnegative)
}
fn z_negative(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    wrap_kind(this, context, ZodSchemaKind::Negative)
}
fn z_finite(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    wrap_kind(this, context, ZodSchemaKind::Finite)
}
fn z_trim(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    wrap_kind(this, context, ZodSchemaKind::Trimmed)
}
fn z_lowercase(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    wrap_kind(this, context, ZodSchemaKind::Lowercase)
}
fn z_uppercase(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    wrap_kind(this, context, ZodSchemaKind::Uppercase)
}
fn z_format(
    this: &JsValue,
    context: &mut Context,
    format: paseo_plugin_runtime::StringFormat,
) -> JsResult<JsValue> {
    wrap_kind(this, context, |inner| {
        ZodSchemaKind::StringFormat(inner, format)
    })
}
fn z_email_method(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    z_format(this, context, paseo_plugin_runtime::StringFormat::Email)
}
fn z_url_method(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    z_format(this, context, paseo_plugin_runtime::StringFormat::Url)
}
fn z_uuid_method(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    z_format(this, context, paseo_plugin_runtime::StringFormat::Uuid)
}
fn z_multiple_of(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let value = args
        .first()
        .and_then(JsValue::as_number)
        .filter(|n| n.is_finite() && *n > 0.0)
        .and_then(serde_json::Number::from_f64)
        .ok_or_else(|| type_error("multipleOf expects a positive finite number"))?;
    wrap_kind(this, context, |inner| {
        ZodSchemaKind::MultipleOf(inner, value)
    })
}
fn z_regex(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let pattern = match args.first() {
        Some(value) if value.is_string() => value.as_string().unwrap().to_std_string_escaped(),
        Some(value) => value
            .as_object()
            .and_then(|object| object.get(js_string!("source"), context).ok())
            .and_then(|source| source.as_string().map(|s| s.to_std_string_escaped()))
            // Boa puts a backslash before every `/` of the source, even one the literal
            // already escaped, so `\/` would otherwise come back as `\\/`.
            .map(|source| source.replace(r"\/", "/"))
            .ok_or_else(|| type_error("regex expects a pattern string or RegExp"))?,
        None => return Err(type_error("regex expects a pattern")),
    };
    z_format(
        this,
        context,
        paseo_plugin_runtime::StringFormat::Regex { pattern },
    )
}
fn z_starts_with(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let prefix = args
        .first()
        .and_then(JsValue::as_string)
        .ok_or_else(|| type_error("startsWith expects a string"))?
        .to_std_string_escaped();
    z_format(
        this,
        context,
        paseo_plugin_runtime::StringFormat::StartsWith { prefix },
    )
}
fn z_ends_with(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let suffix = args
        .first()
        .and_then(JsValue::as_string)
        .ok_or_else(|| type_error("endsWith expects a string"))?
        .to_std_string_escaped();
    z_format(
        this,
        context,
        paseo_plugin_runtime::StringFormat::EndsWith { suffix },
    )
}
fn z_includes(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let substring = args
        .first()
        .and_then(JsValue::as_string)
        .ok_or_else(|| type_error("includes expects a string"))?
        .to_std_string_escaped();
    z_format(
        this,
        context,
        paseo_plugin_runtime::StringFormat::Includes { substring },
    )
}

fn z_default(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let inner = zod_schema_object(this, context)?;
    let fallback = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let literal = if fallback.as_callable().is_some() {
        None
    } else {
        fallback.to_json(context)?
    };
    Ok(create_zod_schema(ZodSchemaKind::Default(inner, fallback, literal), context).into())
}
fn z_catch(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let inner = zod_schema_object(this, context)?;
    let fallback = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let literal = if fallback.as_callable().is_some() {
        None
    } else {
        fallback.to_json(context)?
    };
    Ok(create_zod_schema(ZodSchemaKind::Catch(inner, fallback, literal), context).into())
}

fn z_optional(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let inner = zod_schema_object(this, context)?;
    Ok(create_zod_schema(ZodSchemaKind::Optional(inner), context).into())
}
fn z_nullable(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let inner = zod_schema_object(this, context)?;
    Ok(create_zod_schema(ZodSchemaKind::Nullable(inner), context).into())
}
fn z_nullish(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    z_optional(&z_nullable(this, args, context)?, args, context)
}

fn zod_fields_from_value(
    value: &JsValue,
    context: &mut Context,
) -> JsResult<BTreeMap<String, JsObject>> {
    let Some(shape_object) = value.as_object() else {
        return Err(type_error("expected an object shape"));
    };
    let mut fields = BTreeMap::new();
    for (key, name) in own_string_keys(&shape_object, context)? {
        let value = shape_object.get(key, context)?;
        let Some(schema_object) = value.as_object() else {
            return Err(type_error(format!(
                "z.object field {name:?} is not a supported schema object"
            )));
        };
        if schema_object.downcast_ref::<ZodSchemaData>().is_none() {
            return Err(type_error(format!(
                "z.object field {name:?} is not a schema created by this zod subset"
            )));
        }
        fields.insert(name, schema_object);
    }
    Ok(fields)
}

fn z_object(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let fields = zod_fields_from_value(&shape, context)?;
    Ok(create_zod_schema(ZodSchemaKind::Object(fields), context).into())
}
fn z_strict_object(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let fields = zod_fields_from_value(&shape, context)?;
    Ok(create_zod_schema(ZodSchemaKind::StrictObject(fields), context).into())
}

fn zod_object_fields(kind: &ZodSchemaKind) -> Option<BTreeMap<String, JsObject>> {
    match kind {
        ZodSchemaKind::Object(fields)
        | ZodSchemaKind::StrictObject(fields)
        | ZodSchemaKind::PassthroughObject(fields) => Some(fields.clone()),
        ZodSchemaKind::Described(inner, _)
        | ZodSchemaKind::Bounded(inner, _, _)
        | ZodSchemaKind::Optional(inner)
        | ZodSchemaKind::Nullable(inner)
        | ZodSchemaKind::Default(inner, _, _)
        | ZodSchemaKind::Catch(inner, _, _)
        | ZodSchemaKind::Coerce(inner)
        | ZodSchemaKind::Trimmed(inner)
        | ZodSchemaKind::Lowercase(inner)
        | ZodSchemaKind::Uppercase(inner)
        | ZodSchemaKind::StringFormat(inner, _)
        | ZodSchemaKind::Positive(inner)
        | ZodSchemaKind::Nonnegative(inner)
        | ZodSchemaKind::Negative(inner)
        | ZodSchemaKind::Finite(inner)
        | ZodSchemaKind::MultipleOf(inner, _) => inner
            .downcast_ref::<ZodSchemaData>()
            .and_then(|data| zod_object_fields(&data.kind)),
        _ => None,
    }
}

fn z_strict(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = zod_schema_kind(this, context)?;
    let Some(fields) = zod_object_fields(&kind) else {
        return Err(type_error("strict is only supported on object schemas"));
    };
    Ok(create_zod_schema(ZodSchemaKind::StrictObject(fields), context).into())
}
fn z_passthrough(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = zod_schema_kind(this, context)?;
    let Some(fields) = zod_object_fields(&kind) else {
        return Err(type_error(
            "passthrough is only supported on object schemas",
        ));
    };
    Ok(create_zod_schema(ZodSchemaKind::PassthroughObject(fields), context).into())
}
fn z_strip(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = zod_schema_kind(this, context)?;
    let Some(fields) = zod_object_fields(&kind) else {
        return Err(type_error("strip is only supported on object schemas"));
    };
    Ok(create_zod_schema(ZodSchemaKind::Object(fields), context).into())
}
fn z_extend(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = zod_schema_kind(this, context)?;
    let Some(mut fields) = zod_object_fields(&kind) else {
        return Err(type_error("extend is only supported on object schemas"));
    };
    let extra = args
        .first()
        .ok_or_else(|| type_error("extend expects an object shape"))?;
    fields.extend(zod_fields_from_value(extra, context)?);
    Ok(create_zod_schema(ZodSchemaKind::Object(fields), context).into())
}
fn z_merge(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = zod_schema_kind(this, context)?;
    let Some(mut fields) = zod_object_fields(&kind) else {
        return Err(type_error("merge is only supported on object schemas"));
    };
    let other = args
        .first()
        .ok_or_else(|| type_error("merge expects an object schema"))?;
    let other_kind = zod_schema_kind(other, context)?;
    let Some(other_fields) = zod_object_fields(&other_kind) else {
        return Err(type_error("merge expects an object schema"));
    };
    fields.extend(other_fields);
    Ok(create_zod_schema(ZodSchemaKind::Object(fields), context).into())
}
fn z_keys(args: &[JsValue], context: &mut Context) -> JsResult<Vec<String>> {
    let array = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("expected an array of keys"))?;
    let array = JsArray::from_object(array)?;
    let mut keys = Vec::new();
    for index in 0..array.length(context)? {
        let key = array.get(index, context)?;
        keys.push(
            key.as_string()
                .ok_or_else(|| type_error("keys must be strings"))?
                .to_std_string_escaped(),
        );
    }
    Ok(keys)
}
fn z_pick(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = zod_schema_kind(this, context)?;
    let Some(fields) = zod_object_fields(&kind) else {
        return Err(type_error("pick is only supported on object schemas"));
    };
    let keys = z_keys(args, context)?;
    let fields = fields
        .into_iter()
        .filter(|(name, _)| keys.contains(name))
        .collect();
    Ok(create_zod_schema(ZodSchemaKind::Object(fields), context).into())
}
fn z_omit(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = zod_schema_kind(this, context)?;
    let Some(fields) = zod_object_fields(&kind) else {
        return Err(type_error("omit is only supported on object schemas"));
    };
    let keys = z_keys(args, context)?;
    let fields = fields
        .into_iter()
        .filter(|(name, _)| !keys.contains(name))
        .collect();
    Ok(create_zod_schema(ZodSchemaKind::Object(fields), context).into())
}
fn z_partial(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = zod_schema_kind(this, context)?;
    let Some(fields) = zod_object_fields(&kind) else {
        return Err(type_error("partial is only supported on object schemas"));
    };
    let fields = fields
        .into_iter()
        .map(|(name, field)| {
            let field_kind = field
                .downcast_ref::<ZodSchemaData>()
                .map(|data| data.kind.clone());
            if matches!(field_kind, Some(ZodSchemaKind::Optional(_))) {
                (name, field)
            } else {
                (
                    name,
                    create_zod_schema(ZodSchemaKind::Optional(field), context),
                )
            }
        })
        .collect();
    Ok(create_zod_schema(ZodSchemaKind::Object(fields), context).into())
}
fn z_required(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = zod_schema_kind(this, context)?;
    let Some(fields) = zod_object_fields(&kind) else {
        return Err(type_error("required is only supported on object schemas"));
    };
    let fields = fields
        .into_iter()
        .map(|(name, field)| {
            let field_kind = field
                .downcast_ref::<ZodSchemaData>()
                .map(|data| data.kind.clone());
            match field_kind.as_ref() {
                Some(ZodSchemaKind::Optional(inner))
                | Some(ZodSchemaKind::Default(inner, _, _)) => (name, inner.clone()),
                _ => (name, field),
            }
        })
        .collect();
    Ok(create_zod_schema(ZodSchemaKind::Object(fields), context).into())
}

fn z_array(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let item = args
        .first()
        .ok_or_else(|| type_error("z.array expects an item schema"))?;
    let item = item
        .as_object()
        .filter(|object| object.downcast_ref::<ZodSchemaData>().is_some())
        .ok_or_else(|| type_error("z.array expects a supported schema"))?;
    Ok(create_zod_schema(ZodSchemaKind::Array(item), context).into())
}
fn z_url_factory(_this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(
        ZodSchemaKind::StringFormat(
            create_zod_schema(ZodSchemaKind::String, context),
            paseo_plugin_runtime::StringFormat::Url,
        ),
        context,
    )
    .into())
}
fn z_email(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(
        ZodSchemaKind::StringFormat(
            create_zod_schema(ZodSchemaKind::String, context),
            paseo_plugin_runtime::StringFormat::Email,
        ),
        context,
    )
    .into())
}
fn z_uuid(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(
        ZodSchemaKind::StringFormat(
            create_zod_schema(ZodSchemaKind::String, context),
            paseo_plugin_runtime::StringFormat::Uuid,
        ),
        context,
    )
    .into())
}
fn z_int_factory(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(ZodSchemaKind::Integer, context).into())
}
fn z_json(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(ZodSchemaKind::Unknown, context).into())
}
fn z_enum(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let value = args
        .first()
        .ok_or_else(|| type_error("z.enum expects an array of strings"))?;
    let values = value
        .to_json(context)?
        .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
        .ok_or_else(|| type_error("z.enum expects an array of strings"))?;
    Ok(create_zod_schema(ZodSchemaKind::Enum(values), context).into())
}
fn z_literal(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let value = args
        .first()
        .cloned()
        .ok_or_else(|| type_error("z.literal expects a JSON scalar"))?;
    if let Some(array) = value.as_object().filter(|object| object.is_array()) {
        let array = JsArray::from_object(array)?;
        let mut options = Vec::new();
        for index in 0..array.length(context)? {
            let item = array.get(index, context)?;
            let item = item
                .to_json(context)?
                .ok_or_else(|| type_error("z.literal expects JSON values"))?;
            options.push(create_zod_schema(ZodSchemaKind::Literal(item), context));
        }
        return Ok(create_zod_schema(ZodSchemaKind::Union(options), context).into());
    }
    let value = value
        .to_json(context)?
        .ok_or_else(|| type_error("z.literal expects a JSON scalar"))?;
    Ok(create_zod_schema(ZodSchemaKind::Literal(value), context).into())
}
fn z_number(_this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(ZodSchemaKind::Number, context).into())
}
fn z_int(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = zod_schema_kind(this, context)?;
    let kind = match &kind {
        ZodSchemaKind::Number | ZodSchemaKind::Integer => ZodSchemaKind::Integer,
        _ => return Err(type_error("int is only supported on number schemas")),
    };
    Ok(create_zod_schema(kind, context).into())
}
fn z_string(_this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(ZodSchemaKind::String, context).into())
}
fn z_boolean(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(ZodSchemaKind::Boolean, context).into())
}
fn z_null(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(ZodSchemaKind::Null, context).into())
}
fn z_void(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(ZodSchemaKind::Void, context).into())
}
fn z_unknown(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(ZodSchemaKind::Unknown, context).into())
}
fn z_instanceof(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let uint8 = context
        .intrinsics()
        .constructors()
        .typed_uint8_array()
        .constructor();
    if args.first().and_then(JsValue::as_object).as_ref() != Some(&uint8) {
        return Err(type_error("only z.instanceof(Uint8Array) is supported"));
    }
    Ok(create_zod_schema(ZodSchemaKind::Uint8Array, context).into())
}
fn z_union(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let array = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("z.union expects an array of schemas"))?;
    let array = JsArray::from_object(array)?;
    let mut options = Vec::new();
    for index in 0..array.length(context)? {
        let option = array.get(index, context)?;
        options.push(
            option
                .as_object()
                .filter(|object| object.downcast_ref::<ZodSchemaData>().is_some())
                .ok_or_else(|| type_error("z.union expects an array of schemas"))?,
        );
    }
    Ok(create_zod_schema(ZodSchemaKind::Union(options), context).into())
}
fn z_discriminated_union(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let options_value = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    let array = options_value
        .as_object()
        .ok_or_else(|| type_error("z.discriminatedUnion expects an array of schemas"))?;
    let array = JsArray::from_object(array)?;
    let mut options = Vec::new();
    for index in 0..array.length(context)? {
        let option = array.get(index, context)?;
        options.push(
            option
                .as_object()
                .filter(|object| object.downcast_ref::<ZodSchemaData>().is_some())
                .ok_or_else(|| type_error("z.discriminatedUnion expects an array of schemas"))?,
        );
    }
    Ok(create_zod_schema(ZodSchemaKind::Union(options), context).into())
}
fn z_record(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let schema_object = |value: &JsValue| -> JsResult<JsObject> {
        value
            .as_object()
            .filter(|object| object.downcast_ref::<ZodSchemaData>().is_some())
            .ok_or_else(|| type_error("expected a schema"))
    };
    let (key, value) = match args {
        [key, value] => (schema_object(key)?, schema_object(value)?),
        [value] => (
            create_zod_schema(ZodSchemaKind::String, context),
            schema_object(value)?,
        ),
        _ => {
            return Err(type_error(
                "z.record expects a value schema or key and value schemas",
            ));
        }
    };
    Ok(create_zod_schema(ZodSchemaKind::Record(key, value), context).into())
}
fn z_partial_record(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let [key, value] = args else {
        return Err(type_error("z.partialRecord expects key and value schemas"));
    };
    let schema_object = |value: &JsValue| -> JsResult<JsObject> {
        value
            .as_object()
            .filter(|object| object.downcast_ref::<ZodSchemaData>().is_some())
            .ok_or_else(|| type_error("expected a schema"))
    };
    let key = schema_object(key)?;
    let value = create_zod_schema(ZodSchemaKind::Optional(schema_object(value)?), context);
    Ok(create_zod_schema(ZodSchemaKind::Record(key, value), context).into())
}
fn z_tuple(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let array = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("z.tuple expects an array of schemas"))?;
    let array = JsArray::from_object(array)?;
    let mut items = Vec::new();
    for index in 0..array.length(context)? {
        let item = array.get(index, context)?;
        items.push(
            item.as_object()
                .filter(|object| object.downcast_ref::<ZodSchemaData>().is_some())
                .ok_or_else(|| type_error("z.tuple expects an array of schemas"))?,
        );
    }
    Ok(create_zod_schema(ZodSchemaKind::Tuple(items), context).into())
}
fn z_preprocess(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let schema = args
        .get(1)
        .ok_or_else(|| type_error("z.preprocess expects a schema"))?;
    let object = schema
        .as_object()
        .ok_or_else(|| type_error("z.preprocess expects a schema"))?;
    let data = object
        .downcast_ref::<ZodSchemaData>()
        .ok_or_else(|| type_error("z.preprocess expects a schema"))?;
    let kind = data.kind.clone();
    Ok(create_zod_schema(kind, context).into())
}
fn z_lazy(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(ZodSchemaKind::Unknown, context).into())
}
fn z_custom(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(ZodSchemaKind::Unknown, context).into())
}
fn z_coerce(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let number = NativeFunction::from_copy_closure(|_, _, context| {
        Ok(create_zod_schema(
            ZodSchemaKind::Coerce(create_zod_schema(ZodSchemaKind::Number, context)),
            context,
        )
        .into())
    })
    .to_js_function(context.realm());
    let string = NativeFunction::from_copy_closure(|_, _, context| {
        Ok(create_zod_schema(
            ZodSchemaKind::Coerce(create_zod_schema(ZodSchemaKind::String, context)),
            context,
        )
        .into())
    })
    .to_js_function(context.realm());
    let boolean = NativeFunction::from_copy_closure(|_, _, context| {
        Ok(create_zod_schema(
            ZodSchemaKind::Coerce(create_zod_schema(ZodSchemaKind::Boolean, context)),
            context,
        )
        .into())
    })
    .to_js_function(context.realm());
    let date = NativeFunction::from_copy_closure(|_, _, context| {
        Ok(create_zod_schema(
            ZodSchemaKind::Coerce(create_zod_schema(ZodSchemaKind::String, context)),
            context,
        )
        .into())
    })
    .to_js_function(context.realm());
    let object = ObjectInitializer::new(context)
        .property(js_string!("number"), number, Attribute::all())
        .property(js_string!("string"), string, Attribute::all())
        .property(js_string!("boolean"), boolean, Attribute::all())
        .property(js_string!("date"), date, Attribute::all())
        .build();
    Ok(object.into())
}
fn z_iso(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let make = |format: paseo_plugin_runtime::StringFormat,
                context: &mut Context|
     -> JsResult<JsValue> {
        Ok(create_zod_schema(
            ZodSchemaKind::StringFormat(create_zod_schema(ZodSchemaKind::String, context), format),
            context,
        )
        .into())
    };
    let datetime = NativeFunction::from_copy_closure(|_, _, context| {
        Ok(create_zod_schema(
            ZodSchemaKind::StringFormat(
                create_zod_schema(ZodSchemaKind::String, context),
                paseo_plugin_runtime::StringFormat::DateTime,
            ),
            context,
        )
        .into())
    })
    .to_js_function(context.realm());
    let date = NativeFunction::from_copy_closure(|_, _, context| {
        Ok(create_zod_schema(
            ZodSchemaKind::StringFormat(
                create_zod_schema(ZodSchemaKind::String, context),
                paseo_plugin_runtime::StringFormat::Date,
            ),
            context,
        )
        .into())
    })
    .to_js_function(context.realm());
    let time = NativeFunction::from_copy_closure(|_, _, context| {
        Ok(create_zod_schema(
            ZodSchemaKind::StringFormat(
                create_zod_schema(ZodSchemaKind::String, context),
                paseo_plugin_runtime::StringFormat::Time,
            ),
            context,
        )
        .into())
    })
    .to_js_function(context.realm());
    let object = ObjectInitializer::new(context)
        .property(js_string!("datetime"), datetime, Attribute::all())
        .property(js_string!("date"), date, Attribute::all())
        .property(js_string!("time"), time, Attribute::all())
        .build();
    let _ = make;
    Ok(object.into())
}

fn zod_parse(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    parse_zod_input(this, args, context).map(|(normalized, _)| normalized)
}
fn zod_safe_parse(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let result = parse_zod_input(this, args, context);
    let mut object = ObjectInitializer::new(context);
    match result {
        Ok((normalized, _)) => {
            object.property(js_string!("success"), true, Attribute::all());
            object.property(js_string!("data"), normalized, Attribute::all());
        }
        Err(error) => {
            object.property(js_string!("success"), false, Attribute::all());
            object.property(
                js_string!("error"),
                js_string!(error.to_string().as_str()),
                Attribute::all(),
            );
        }
    }
    Ok(object.build().into())
}
fn zod_parse_async(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let result = parse_zod_input(this, args, context).map(|(normalized, _)| normalized);
    Ok(JsPromise::from_result(result, context)?.into())
}

fn resolve_defaults(schema: &JsObject, input: JsValue, context: &mut Context) -> JsResult<JsValue> {
    let data = schema
        .downcast_ref::<ZodSchemaData>()
        .ok_or_else(|| type_error("expected schema"))?;
    match &data.kind {
        ZodSchemaKind::Default(inner, fallback, _) => {
            let value = if !input.is_undefined() {
                input
            } else if let Some(factory) = fallback.as_callable() {
                factory.call(&JsValue::undefined(), &[], context)?
            } else {
                fallback.clone()
            };
            resolve_defaults(inner, value, context)
        }
        ZodSchemaKind::Catch(inner, fallback, _) => {
            match resolve_defaults(inner, input.clone(), context) {
                Ok(value) => Ok(value),
                Err(_) => {
                    if let Some(factory) = fallback.as_callable() {
                        factory.call(&JsValue::undefined(), &[], context)
                    } else {
                        Ok(fallback.clone())
                    }
                }
            }
        }
        ZodSchemaKind::Nullable(inner)
        | ZodSchemaKind::Optional(inner)
        | ZodSchemaKind::Described(inner, _)
        | ZodSchemaKind::Bounded(inner, _, _)
        | ZodSchemaKind::Coerce(inner)
        | ZodSchemaKind::Trimmed(inner)
        | ZodSchemaKind::Lowercase(inner)
        | ZodSchemaKind::Uppercase(inner)
        | ZodSchemaKind::StringFormat(inner, _)
        | ZodSchemaKind::Positive(inner)
        | ZodSchemaKind::Nonnegative(inner)
        | ZodSchemaKind::Negative(inner)
        | ZodSchemaKind::Finite(inner)
        | ZodSchemaKind::MultipleOf(inner, _) => resolve_defaults(inner, input, context),
        ZodSchemaKind::Array(item) => {
            let Some(source) = input.as_object().filter(|object| object.is_array()) else {
                return Ok(input);
            };
            let source = JsArray::from_object(source)?;
            let result = JsArray::new(context)?;
            for index in 0..source.length(context)? {
                let value = resolve_defaults(item, source.get(index, context)?, context)?;
                result.push(value, context)?;
            }
            Ok(result.into())
        }
        ZodSchemaKind::Tuple(items) => {
            let Some(source) = input.as_object().filter(|object| object.is_array()) else {
                return Ok(input);
            };
            let source = JsArray::from_object(source)?;
            let result = JsArray::new(context)?;
            for (index, item) in items.iter().enumerate() {
                let value = source
                    .get(index as u32, context)
                    .ok()
                    .unwrap_or_else(JsValue::undefined);
                result.push(resolve_defaults(item, value, context)?, context)?;
            }
            Ok(result.into())
        }
        ZodSchemaKind::Record(_, value_schema) => {
            let Some(source) = input.as_object().filter(|object| !object.is_array()) else {
                return Ok(input);
            };
            let result = JsObject::with_object_proto(context.intrinsics());
            for key in source.own_property_keys(context)? {
                let value = source.get(key.clone(), context)?;
                let value = resolve_defaults(value_schema, value, context)?;
                result.create_data_property_or_throw(key, value, context)?;
            }
            Ok(result.into())
        }
        ZodSchemaKind::Object(fields)
        | ZodSchemaKind::StrictObject(fields)
        | ZodSchemaKind::PassthroughObject(fields) => {
            let Some(source) = input.as_object().filter(|object| !object.is_array()) else {
                return Ok(input);
            };
            let result = JsObject::with_object_proto(context.intrinsics());
            for key in source.own_property_keys(context)? {
                let PropertyKey::String(name) = &key else {
                    continue;
                };
                let name_string = name.to_std_string_escaped();
                let value = source.get(key.clone(), context)?;
                let value = if let Some(field) = fields.get(&name_string) {
                    resolve_defaults(field, value, context)?
                } else {
                    value
                };
                if !value.is_undefined() {
                    result.create_data_property_or_throw(key, value, context)?;
                }
            }
            for (key, field) in fields {
                if source.has_own_property(JsString::from(key.as_str()), context)? {
                    continue;
                }
                let name = JsString::from(key.as_str());
                let value = resolve_defaults(field, JsValue::undefined(), context)?;
                if !value.is_undefined() {
                    result.create_data_property_or_throw(name, value, context)?;
                }
            }
            Ok(result.into())
        }
        ZodSchemaKind::Union(options) => {
            for option in options {
                if let Ok(value) = zod_parse(
                    &option.clone().into(),
                    std::slice::from_ref(&input),
                    context,
                ) {
                    return Ok(value);
                }
            }
            Ok(input)
        }
        _ => Ok(input),
    }
}

fn parse_zod_input(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<(JsValue, PluginSchemaShape)> {
    let schema = this
        .as_object()
        .ok_or_else(|| type_error("expected schema"))?;
    let shape = schema_shape_from_object(&schema).map_err(type_error)?;
    let input = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let input = resolve_defaults(&schema, input, context)?;
    if crate::runtime::accepts_bytes(&shape)
        && let Some(object) = input.as_object()
        && JsUint8Array::from_object(object).is_ok()
    {
        return Ok((input, shape));
    }
    let json = input
        .to_json(context)
        .map_err(|error| type_error(format!("zod input is not JSON-compatible: {error}")))?;
    let Some(normalized) = shape.validate_input(json.as_ref()).map_err(type_error)? else {
        return Ok((JsValue::undefined(), shape));
    };
    let normalized = JsValue::from_json(&normalized, context)
        .map_err(|error| type_error(format!("could not convert zod output: {error}")))?;
    Ok((normalized, shape))
}

pub(crate) fn schema_shape_from_value(value: &JsValue) -> Result<PluginSchemaShape, String> {
    let Some(object) = value.as_object() else {
        return Err("schema value is not an object".to_owned());
    };
    schema_shape_from_object(&object)
}

fn schema_shape_from_object(object: &JsObject) -> Result<PluginSchemaShape, String> {
    let Some(data) = object.downcast_ref::<ZodSchemaData>() else {
        return Err("schema object was not created by the supported zod subset".to_owned());
    };
    let inner_shape = |inner: &JsObject| -> Result<Box<PluginSchemaShape>, String> {
        Ok(Box::new(schema_shape_from_object(inner)?))
    };
    match &data.kind {
        ZodSchemaKind::Default(inner, _, None) => schema_shape_from_object(inner),
        ZodSchemaKind::Nullable(inner) => Ok(PluginSchemaShape::Nullable {
            inner: inner_shape(inner)?,
        }),
        ZodSchemaKind::Union(options) => Ok(PluginSchemaShape::Union {
            options: options
                .iter()
                .map(schema_shape_from_object)
                .collect::<Result<_, _>>()?,
        }),
        ZodSchemaKind::Uint8Array => Ok(PluginSchemaShape::Uint8Array),
        ZodSchemaKind::Unknown => Ok(PluginSchemaShape::Unknown),
        ZodSchemaKind::Void => Ok(PluginSchemaShape::Void),
        ZodSchemaKind::Boolean => Ok(PluginSchemaShape::Boolean),
        ZodSchemaKind::Integer => Ok(PluginSchemaShape::Integer),
        ZodSchemaKind::Null => Ok(PluginSchemaShape::Null),
        ZodSchemaKind::Number => Ok(PluginSchemaShape::Number),
        ZodSchemaKind::String => Ok(PluginSchemaShape::String),
        ZodSchemaKind::Url => Ok(PluginSchemaShape::Url),
        ZodSchemaKind::Array(item) => Ok(PluginSchemaShape::Array(inner_shape(item)?)),
        ZodSchemaKind::Optional(inner) => Ok(PluginSchemaShape::Optional(inner_shape(inner)?)),
        ZodSchemaKind::Default(inner, _, Some(value)) => Ok(PluginSchemaShape::Default(
            inner_shape(inner)?,
            value.clone(),
        )),
        ZodSchemaKind::Catch(inner, _, Some(value)) => {
            Ok(PluginSchemaShape::Catch(inner_shape(inner)?, value.clone()))
        }
        ZodSchemaKind::Catch(inner, _, None) => schema_shape_from_object(inner),
        ZodSchemaKind::Object(fields) => {
            let mut shape = BTreeMap::new();
            for (name, object) in fields {
                shape.insert(name.clone(), schema_shape_from_object(object)?);
            }
            Ok(PluginSchemaShape::Object { fields: shape })
        }
        ZodSchemaKind::StrictObject(fields) => {
            let mut shape = BTreeMap::new();
            for (name, object) in fields {
                shape.insert(name.clone(), schema_shape_from_object(object)?);
            }
            Ok(PluginSchemaShape::StrictObject { fields: shape })
        }
        ZodSchemaKind::PassthroughObject(fields) => {
            let mut shape = BTreeMap::new();
            for (name, object) in fields {
                shape.insert(name.clone(), schema_shape_from_object(object)?);
            }
            Ok(PluginSchemaShape::PassthroughObject { fields: shape })
        }
        ZodSchemaKind::Enum(values) => Ok(PluginSchemaShape::Enum {
            values: values.clone(),
        }),
        ZodSchemaKind::Literal(value) => Ok(PluginSchemaShape::Literal {
            value: value.clone(),
        }),
        ZodSchemaKind::Described(inner, description) => Ok(PluginSchemaShape::Described {
            inner: inner_shape(inner)?,
            description: description.clone(),
        }),
        ZodSchemaKind::Bounded(inner, min, max) => Ok(PluginSchemaShape::Bounded {
            inner: inner_shape(inner)?,
            min: min.clone(),
            max: max.clone(),
        }),
        ZodSchemaKind::Record(key, value) => Ok(PluginSchemaShape::Record {
            key: inner_shape(key)?,
            value: inner_shape(value)?,
        }),
        ZodSchemaKind::Tuple(items) => Ok(PluginSchemaShape::Tuple(
            items
                .iter()
                .map(schema_shape_from_object)
                .collect::<Result<_, _>>()?,
        )),
        ZodSchemaKind::Coerce(inner) => Ok(PluginSchemaShape::Coerce(inner_shape(inner)?)),
        ZodSchemaKind::Trimmed(inner) => Ok(PluginSchemaShape::Trimmed(inner_shape(inner)?)),
        ZodSchemaKind::Lowercase(inner) => Ok(PluginSchemaShape::Lowercase(inner_shape(inner)?)),
        ZodSchemaKind::Uppercase(inner) => Ok(PluginSchemaShape::Uppercase(inner_shape(inner)?)),
        ZodSchemaKind::StringFormat(inner, format) => Ok(PluginSchemaShape::StringFormat {
            inner: inner_shape(inner)?,
            format: format.clone(),
        }),
        ZodSchemaKind::Positive(inner) => Ok(PluginSchemaShape::Positive(inner_shape(inner)?)),
        ZodSchemaKind::Nonnegative(inner) => {
            Ok(PluginSchemaShape::Nonnegative(inner_shape(inner)?))
        }
        ZodSchemaKind::Negative(inner) => Ok(PluginSchemaShape::Negative(inner_shape(inner)?)),
        ZodSchemaKind::Finite(inner) => Ok(PluginSchemaShape::Finite(inner_shape(inner)?)),
        ZodSchemaKind::MultipleOf(inner, value) => Ok(PluginSchemaShape::MultipleOf(
            inner_shape(inner)?,
            value.clone(),
        )),
    }
}

fn define_rpc(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let definition = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let Some(definition_object) = definition.as_object() else {
        return Err(type_error("defineRpc expects a definition object"));
    };
    let name_value = definition_object.get(js_string!("name"), context)?;
    let Some(name) = name_value.as_string() else {
        return Err(type_error("plugin RPC definition requires a string name"));
    };
    let original_name = name.to_std_string_escaped();
    let normalized_name = original_name.trim().to_owned();
    if !valid_rpc_name(&normalized_name) {
        return Err(type_error(format!(
            "Invalid plugin RPC method: {original_name}"
        )));
    }
    let result = JsObject::with_object_proto(context.intrinsics());
    for (key, property_name) in own_string_keys(&definition_object, context)? {
        let value = if property_name == "name" {
            js_string!(normalized_name.as_str()).into()
        } else {
            definition_object.get(key.clone(), context)?
        };
        result.create_data_property_or_throw(key, value, context)?;
    }
    Ok(result.into())
}

fn valid_rpc_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z'))
        && bytes.all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
}

// ---- automatic JSX runtime ---------------------------------------------

enum JsxKeyPrecedence {
    Explicit,
    DefinedProps,
}

fn jsx_automatic(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let type_value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let props = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    create_jsx_element(
        type_value,
        &props,
        args.get(2),
        None,
        JsxKeyPrecedence::DefinedProps,
        context,
    )
}

pub(crate) fn jsx_create_element(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let type_value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let props = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    let children = args.get(2..).unwrap_or(&[]);
    create_jsx_element(
        type_value,
        &props,
        None,
        Some(children),
        JsxKeyPrecedence::Explicit,
        context,
    )
}

fn create_jsx_element(
    type_value: JsValue,
    props_value: &JsValue,
    explicit_key: Option<&JsValue>,
    children: Option<&[JsValue]>,
    key_precedence: JsxKeyPrecedence,
    context: &mut Context,
) -> JsResult<JsValue> {
    let (props, props_key) = copy_jsx_props(props_value, context)?;
    let key = match key_precedence {
        JsxKeyPrecedence::DefinedProps => match props_key {
            Some(key) if !key.is_undefined() => Some(key),
            _ => explicit_key.cloned(),
        },
        JsxKeyPrecedence::Explicit => match explicit_key {
            Some(key) if !key.is_undefined() => Some(key.clone()),
            _ => props_key,
        },
    };
    let key = match key {
        Some(key) if !key.is_undefined() => JsValue::from(key.to_string(context)?),
        _ => JsValue::null(),
    };
    if let Some(children) = children {
        if children.len() == 1 {
            props.create_data_property_or_throw(
                js_string!("children"),
                children[0].clone(),
                context,
            )?;
        } else if children.len() > 1 {
            props.create_data_property_or_throw(
                js_string!("children"),
                JsArray::from_iter(children.iter().cloned(), context),
                context,
            )?;
        }
    }
    let mut element = ObjectInitializer::new(context);
    element.property(js_string!("type"), type_value, Attribute::all());
    element.property(js_string!("key"), key, Attribute::all());
    element.property(js_string!("props"), props, Attribute::all());
    Ok(element.build().into())
}

fn copy_jsx_props(
    source: &JsValue,
    context: &mut Context,
) -> JsResult<(JsObject, Option<JsValue>)> {
    let props = JsObject::with_object_proto(context.intrinsics());
    let mut key = None;
    let Some(source_object) = source.as_object() else {
        return Ok((props, key));
    };
    for property_key in source_object.own_property_keys(context)? {
        let name = match &property_key {
            PropertyKey::String(string) => string.to_std_string_escaped(),
            PropertyKey::Index(index) => index.get().to_string(),
            PropertyKey::Symbol(_) => continue,
        };
        let value = source_object.get(property_key.clone(), context)?;
        if name == "key" {
            key = Some(value);
        } else {
            props.create_data_property_or_throw(property_key, value, context)?;
        }
    }
    Ok((props, key))
}

// ---- AbortController subset --------------------------------------------

pub(crate) fn install_abort_controller(context: &mut Context) -> JsResult<()> {
    let factory = context.eval(boa_engine::Source::from_bytes(concat!(
        "(",
        include_str!("../../plugin-runtime/src/runtime/abort.js"),
        ")"
    )))?;
    let options = ObjectInitializer::new(context)
        .function(
            NativeFunction::from_copy_closure(abort_create_id),
            js_string!("createId"),
            0,
        )
        .function(
            NativeFunction::from_copy_closure(abort_notify),
            js_string!("notifyAbort"),
            2,
        )
        .build();
    let controller = factory
        .as_callable()
        .ok_or_else(|| type_error("abort controller factory is not callable"))?
        .call(&JsValue::undefined(), &[options.into()], context)?;
    let controller = controller
        .as_object()
        .ok_or_else(|| type_error("abort controller factory did not return a function"))?;
    for name in ["AbortController", "AbortSignal"] {
        let value = controller.get(JsString::from(name), context)?;
        context.register_global_property(JsString::from(name), value, Attribute::all())?;
    }
    Ok(())
}

fn abort_create_id(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let id = {
        let mut state = state.0.borrow_mut();
        let id = state.next_abort_id;
        state.next_abort_id += 1;
        id
    };
    Ok(JsValue::from(id as f64))
}

fn abort_notify(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(abort_id) = args
        .first()
        .and_then(JsValue::as_number)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| value as u64)
    else {
        return Ok(JsValue::undefined());
    };
    notify_abort_signal(abort_id, context)?;
    Ok(JsValue::undefined())
}

pub(crate) fn notify_abort_signal(abort_id: u64, context: &mut Context) -> JsResult<()> {
    let state = HostStateHandle::get(context)?;
    let rejections = {
        let mut state = state.0.borrow_mut();
        state.aborted_signals.insert(abort_id);
        let mut rejections = Vec::new();
        let operation_ids = state
            .pending_operations
            .iter()
            .filter_map(|(id, operation)| {
                (operation.abort_signal() == Some(abort_id)).then_some(*id)
            })
            .collect::<Vec<_>>();
        for operation_id in operation_ids {
            if let Some(PendingOperation::Subscription(mut subscription)) =
                state.pending_operations.remove(&operation_id)
            {
                state.host.cancel_rpc(operation_id);
                rejections.extend(subscription.ready.take());
            }
        }
        rejections
    };
    for resolvers in rejections {
        let error: JsError = JsNativeError::typ()
            .with_message("Subscription released")
            .into();
        let error = error.into_opaque(context)?;
        let _ = resolvers
            .reject
            .call(&JsValue::undefined(), &[error], context);
    }
    Ok(())
}

pub(crate) fn abort_signal_id(signal: &JsValue, context: &mut Context) -> JsResult<Option<u64>> {
    let Some(object) = signal.as_object() else {
        return Ok(None);
    };
    let id = object.get(js_string!("__paseoAbortId"), context)?;
    Ok(id
        .as_number()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| value as u64))
}

// ---- client context and contribution registry ---------------------------

/// A component as a callable. React wrappers are valid components: memo/forwardRef resolve when
/// they render.
pub(crate) fn component_function(
    value: &JsValue,
    context: &mut Context,
) -> JsResult<Option<JsFunction>> {
    let Some(object) = value.as_object() else {
        return Ok(None);
    };
    if let Some(function) = JsFunction::from_object(object.clone()) {
        return Ok(Some(function));
    }
    if !object.has_property(js_string!("$$typeof"), context)? {
        return Ok(None);
    }
    Ok(Some(
        NativeFunction::from_copy_closure_with_captures(
            |this, args, wrapper, context| {
                let field = if wrapper.has_property(js_string!("type"), context)? {
                    "type"
                } else {
                    "render"
                };
                extract_function(wrapper, field, context)?.call(this, args, context)
            },
            object,
        )
        .to_js_function(context.realm()),
    ))
}

fn register_surface(
    _this: &JsValue,
    args: &[JsValue],
    kind: &RegistrationKind,
    context: &mut Context,
) -> JsResult<JsValue> {
    let kind = *kind;
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| plugin_error("addScreen takes { id, title, Component }"))?;
    let id = kind.id(&source, context)?;
    let value = source.get(js_string!("title"), context)?;
    let title = if value.is_callable() {
        None
    } else {
        plugin_text(&value, context)?
    };
    if title.is_none() && kind != RegistrationKind::Screen {
        return Err(plugin_error(format!("{} has no title", kind.subject(&id))));
    }
    if title.is_none() && !value.is_callable() {
        return Err(plugin_error(format!(
            "Screen {id} needs a title: a non-empty string or a function of params"
        )));
    }
    let icon = if kind == RegistrationKind::WorkspaceRowBadgeItem {
        kind.needs_icon(&id, &source, context)?;
        parse_component_icon(&source, context)?
    } else {
        None
    };
    let component = source.get(js_string!("Component"), context)?;
    let component =
        component_function(&component, context)?.ok_or_else(|| kind.not_a_component(&id))?;
    let snapshot = ObjectInitializer::new(context)
        .property(js_string!("title"), value, Attribute::all())
        .build();
    let handle = HostStateHandle::get(context)?;
    let mut state = handle.0.borrow_mut();
    ensure_unique_contribution(&state, kind, &id)?;
    let registration_id = state.allocate_registration_id();
    match kind {
        RegistrationKind::SidebarHeaderItem => {
            state.sidebar_header_items.insert(
                registration_id,
                ComponentRegistration {
                    registration_id,
                    metadata: crate::PluginSidebarHeaderItem {
                        id,
                        title: title.expect("validated sidebar title"),
                    },
                    component,
                },
            );
        }
        RegistrationKind::SidebarFooterItem | RegistrationKind::SidebarFooterIcon => {
            state.sidebar_footer_items.insert(
                registration_id,
                ComponentRegistration {
                    registration_id,
                    metadata: crate::PluginSidebarFooterItem {
                        id,
                        title: title.expect("validated sidebar title"),
                        icon: kind == RegistrationKind::SidebarFooterIcon,
                    },
                    component,
                },
            );
        }
        RegistrationKind::WorkspaceRowBadgeItem => {
            state.workspace_row_badge_items.insert(
                registration_id,
                ComponentRegistration {
                    registration_id,
                    metadata: crate::PluginWorkspaceRowBadgeItem {
                        id,
                        title: title.expect("validated badge title"),
                        icon,
                    },
                    component,
                },
            );
        }
        RegistrationKind::ComposerPillItem => {
            state.composer_pill_items.insert(
                registration_id,
                ComponentRegistration {
                    registration_id,
                    metadata: crate::PluginComposerPillItem {
                        id,
                        title: title.expect("validated pill item title"),
                    },
                    component,
                },
            );
        }
        _ => {
            state.screens.insert(
                registration_id,
                ComponentRegistration {
                    registration_id,
                    metadata: crate::PluginScreen { id, title },
                    component,
                },
            );
        }
    }
    state.registrations.insert(
        registration_id,
        Registration {
            kind,
            source: snapshot,
        },
    );
    state.publish_contributions();
    Ok(registration_remover(registration_id, context))
}

/// The pre-0.11 `addSurface(id, Component)`: a screen titled by its id.
fn add_surface(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let [id, component, ..] = args else {
        return add_component_contribution(this, args, context);
    };
    if !id.is_string() {
        return add_component_contribution(this, args, context);
    }
    let source = ObjectInitializer::new(context)
        .property(js_string!("id"), id.clone(), Attribute::all())
        .property(js_string!("title"), id.clone(), Attribute::all())
        .property(js_string!("Component"), component.clone(), Attribute::all())
        .build();
    register_surface(this, &[source.into()], &RegistrationKind::Screen, context)
}

/// The pre-0.11 `addSidebarItem({ id, title, icon, surface })`.
fn add_sidebar_item(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("addSidebarItem expects a registration object"))?;
    let kind = RegistrationKind::LegacySidebarItem;
    let id = contribution_id(&source, "id", "sidebar item id", context)?;
    let surface = contribution_id(&source, "surface", "sidebar surface id", context)?;
    let title = kind.title(&id, &source, context)?;
    kind.needs_icon(&id, &source, context)?;
    let icon = parse_component_icon(&source, context)?;
    let handle = HostStateHandle::get(context)?;
    let mut state = handle.0.borrow_mut();
    ensure_unique_contribution(&state, kind, &id)?;
    let registration_id = state.allocate_registration_id();
    state.legacy_sidebar_items.insert(
        registration_id,
        crate::PluginLegacySidebarItem {
            id,
            title,
            icon,
            surface,
        },
    );
    state
        .registrations
        .insert(registration_id, Registration { kind, source });
    state.publish_contributions();
    Ok(registration_remover(registration_id, context))
}

fn register_generic_contribution(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("expected a contribution object"))?;
    if let Some(id) = optional_string(&source, "id", context)?
        && !valid_contribution_id(&id)
    {
        return Err(type_error(format!("Invalid contribution ID: {id}")));
    }
    let state = HostStateHandle::get(context)?;
    let registration_id = {
        let mut state = state.0.borrow_mut();
        let registration_id = state.allocate_registration_id();
        state.registrations.insert(
            registration_id,
            Registration {
                kind: RegistrationKind::Generic,
                source,
            },
        );
        registration_id
    };
    Ok(registration_remover(registration_id, context))
}

fn add_slash_command(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("addSlashCommand expects a registration object"))?;
    let kind = RegistrationKind::SlashCommand;
    let label = format!("{} name", kind.name());
    let name = contribution_id(&source, "name", &label, context)?;
    let subject = kind.subject(&name);
    let state = HostStateHandle::get(context)?;
    ensure_unique_contribution(&state.0.borrow(), kind, &name)?;
    let description = source.get(js_string!("description"), context)?;
    let description = plugin_text(&description, context)?
        .ok_or_else(|| plugin_error(format!("{subject} has no description")))?;
    let place = source.get(js_string!("context"), context)?;
    let place = place
        .as_string()
        .map(|place| place.to_std_string_escaped())
        .ok_or_else(|| plugin_error(format!("{subject} has invalid context")))?;
    if !matches!(place.as_str(), "workspace" | "agent") {
        let what = format!("client slash command {name}: unsupported context \"{place}\"");
        warn_skipped(&what, context)?;
        return Ok(crate::shortcuts::nothing_registered(context));
    }
    let on_submit = source.get(js_string!("onSubmit"), context)?;
    let on_submit = on_submit
        .as_object()
        .and_then(JsFunction::from_object)
        .ok_or_else(|| plugin_error(format!("{subject} has no callback")))?;
    let hint = source.get(js_string!("argumentHint"), context)?;
    let metadata = crate::SlashCommandContribution {
        argument_hint: plugin_text(&hint, context)?.unwrap_or_default(),
        name,
        description,
        context: place,
    };
    let registration_id = {
        let mut state = state.0.borrow_mut();
        let id = state.allocate_registration_id();
        let command = SlashCommandRegistration {
            metadata,
            on_submit,
        };
        state.slash_commands.insert(id, command);
        state
            .registrations
            .insert(id, Registration { kind, source });
        state.publish_contributions();
        id
    };
    Ok(registration_remover(registration_id, context))
}

fn add_component_contribution(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("expected a registration object"))?;
    let id = required_string(&source, "id", context)?;
    if !valid_contribution_id(&id) {
        return Err(type_error(format!("Invalid contribution ID: {id}")));
    }
    let component = extract_function(&source, "Component", context)?;
    let _ = component;
    register_generic_contribution(_this, args, context)
}

fn add_header_button(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    add_button(args, true, context)
}

fn workspace_layout_state(context: &mut Context) -> JsResult<JsValue> {
    let panes = JsArray::new(context)?;
    let tabs = JsArray::new(context)?;
    let explorer = ObjectInitializer::new(context)
        .property(js_string!("visible"), false, Attribute::all())
        .build();
    let state = ObjectInitializer::new(context)
        .property(js_string!("panes"), panes, Attribute::all())
        .property(js_string!("tabs"), tabs, Attribute::all())
        .property(
            js_string!("focusedPaneId"),
            JsValue::null(),
            Attribute::all(),
        )
        .property(
            js_string!("focusedTabId"),
            JsValue::null(),
            Attribute::all(),
        )
        .property(js_string!("explorer"), explorer, Attribute::all())
        .build();
    Ok(state.into())
}

fn workspace_layout_open(
    _this: &JsValue,
    args: &[JsValue],
    workspace_id: &str,
    context: &mut Context,
) -> JsResult<JsValue> {
    let target = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("workspaceLayout.open expects a panel target"))?;
    let panel_id = target
        .get(js_string!("panelId"), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .ok_or_else(|| type_error("workspaceLayout.open requires a panelId"))?;
    let panel_id = panel_id
        .split_once('/')
        .map_or(panel_id.as_str(), |(_, local)| local)
        .to_owned();
    let params = target.get(js_string!("params"), context)?;
    let agent_id = params
        .as_object()
        .and_then(|params| params.get(js_string!("agentId"), context).ok())
        .and_then(|value| value.as_string().map(|s| s.to_std_string_escaped()));
    let location = args
        .get(1)
        .and_then(JsValue::as_object)
        .and_then(|options| options.get(js_string!("placement"), context).ok())
        .and_then(|placement| placement.as_object())
        .and_then(|placement| {
            placement
                .get(js_string!("type"), context)
                .ok()
                .and_then(|kind| kind.as_string().map(|s| s.to_std_string_escaped()))
        })
        .and_then(|kind| (kind == "explorer").then_some("explorer".to_owned()));
    let state = HostStateHandle::get(context)?;
    let (shared, tab_id) = {
        let mut state = state.0.borrow_mut();
        let tab_id = state.allocate_operation_id();
        (state.shared.clone(), tab_id)
    };
    emit_event(
        &shared,
        PluginUiEvent::OpenPanelRequested {
            panel_id,
            workspace_id: if workspace_id.is_empty() {
                None
            } else {
                Some(workspace_id.to_owned())
            },
            agent_id,
            location,
        },
    );
    let result = ObjectInitializer::new(context)
        .property(
            js_string!("tabId"),
            JsString::from(format!("tab-{tab_id}")),
            Attribute::all(),
        )
        .property(js_string!("paneId"), JsValue::null(), Attribute::all())
        .build();
    Ok(result.into())
}

fn workspace_layout_noop(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::undefined())
}

fn workspace_layout_get(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    workspace_layout_state(context)
}

fn workspace_layout_subscribe(
    _: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    Ok(
        NativeFunction::from_copy_closure(|_, _, _| Ok(JsValue::undefined()))
            .to_js_function(context.realm())
            .into(),
    )
}

pub(crate) fn create_workspace_layout_handle(
    workspace_id: &str,
    context: &mut Context,
) -> JsResult<JsObject> {
    let state = HostStateHandle::get(context)?;
    if let Some(handle) = state.0.borrow().workspace_layouts.get(workspace_id) {
        return Ok(handle.clone());
    }
    let explorer = {
        let mut explorer = ObjectInitializer::new(context);
        for name in ["show", "hide", "toggle"] {
            explorer.function(
                NativeFunction::from_copy_closure(workspace_layout_noop),
                JsString::from(name),
                0,
            );
        }
        explorer.build()
    };
    let mut handle = ObjectInitializer::new(context);
    handle.property(
        js_string!("workspaceId"),
        JsString::from(workspace_id),
        Attribute::all(),
    );
    handle.function(
        NativeFunction::from_copy_closure_with_captures(
            |this, args, id: &String, context| workspace_layout_open(this, args, id, context),
            workspace_id.to_owned(),
        ),
        js_string!("open"),
        2,
    );
    for name in ["focus", "close", "closePane"] {
        handle.function(
            NativeFunction::from_copy_closure(workspace_layout_noop),
            JsString::from(name),
            1,
        );
    }
    handle.function(
        NativeFunction::from_copy_closure(|_, args, context| {
            let Some(target) = args.first().and_then(JsValue::as_object) else {
                return Ok(JsValue::undefined());
            };
            let tab_id = target
                .get(js_string!("tabId"), context)
                .ok()
                .and_then(|value| value.as_string().map(|s| s.to_std_string_escaped()))
                .unwrap_or_default();
            Ok(ObjectInitializer::new(context)
                .property(
                    js_string!("tabId"),
                    JsString::from(tab_id),
                    Attribute::all(),
                )
                .property(js_string!("paneId"), JsValue::null(), Attribute::all())
                .build()
                .into())
        }),
        js_string!("move"),
        2,
    );
    handle.property(js_string!("explorer"), explorer, Attribute::all());
    handle.function(
        NativeFunction::from_copy_closure(workspace_layout_get),
        js_string!("get"),
        0,
    );
    handle.function(
        NativeFunction::from_copy_closure(workspace_layout_subscribe),
        js_string!("subscribe"),
        1,
    );
    let handle = handle.build();
    state
        .0
        .borrow_mut()
        .workspace_layouts
        .insert(workspace_id.to_owned(), handle.clone());
    Ok(handle)
}

fn use_workspace_layout(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let workspace_id = args
        .first()
        .and_then(JsValue::as_string)
        .ok_or_else(|| type_error("useWorkspaceLayout requires a workspace id"))?
        .to_std_string_escaped();
    let handle = create_workspace_layout_handle(&workspace_id, context)?;
    if let Some(selector) = args
        .get(1)
        .and_then(|value| value.as_object())
        .and_then(JsFunction::from_object)
    {
        let state = workspace_layout_state(context)?;
        selector.call(&JsValue::undefined(), &[state], context)
    } else {
        Ok(handle.into())
    }
}

fn use_agent(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let hook = next_hook(context)?;
    let id = entity_id(args.first(), context)?
        .ok_or_else(|| type_error("useAgent requires an agent id"))?;
    let mut agent = find_entity("agents", args.first(), context)?;
    let found = agent.clone();
    let input = render_input(context).unwrap_or_else(|| PanelRenderInput::new("", ""));
    // The panel can be drawn before the host published its directory.
    if agent.is_null() && input.agent_id.as_deref() == Some(id.as_str()) {
        let labels = JsObject::with_object_proto(context.intrinsics());
        let metadata = JsObject::with_object_proto(context.intrinsics());
        let mut known = ObjectInitializer::new(context);
        for (name, value) in [
            ("id", JsString::from(id.as_str()).into()),
            (
                "workspaceId",
                JsString::from(input.workspace_id.as_str()).into(),
            ),
            ("provider", js_string!("").into()),
            ("title", JsValue::null()),
            ("status", js_string!("idle").into()),
            ("model", JsValue::null()),
            ("currentModeId", JsValue::null()),
            ("thinkingOptionId", JsValue::null()),
            ("parentAgentId", JsValue::null()),
            ("background", JsValue::from(false)),
            ("labels", labels.into()),
            ("metadata", metadata.into()),
        ] {
            known.property(JsString::from(name), value, Attribute::all());
        }
        agent = known.build().into();
    }
    let target = args.first().cloned().unwrap_or_default();
    select_entity(hook, ("agents", &target, found), agent, args, context)
}

fn use_project(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let hook = next_hook(context)?;
    let project = find_entity("projects", args.first(), context)?;
    let target = args.first().cloned().unwrap_or_default();
    let found = ("projects", &target, project.clone());
    select_entity(hook, found, project, args, context)
}

fn use_terminal(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let hook = next_hook(context)?;
    let terminal = find_entity("terminals", args.first(), context)?;
    let target = args.first().cloned().unwrap_or_default();
    let found = ("terminals", &target, terminal.clone());
    select_entity(hook, found, terminal, args, context)
}

/// The id in a ref, or the string id older plugins pass.
fn entity_id(target: Option<&JsValue>, context: &mut Context) -> JsResult<Option<String>> {
    let id = match target {
        Some(target) if target.is_object() => target
            .as_object()
            .expect("checked object")
            .get(js_string!("id"), context)?,
        Some(target) => target.clone(),
        None => return Ok(None),
    };
    Ok(id.as_string().map(|id| id.to_std_string_escaped()))
}

/// The exports of `entities.js`, one set per runtime.
pub(crate) fn entity_exports(context: &mut Context) -> JsResult<JsObject> {
    let state = HostStateHandle::get(context)?;
    if let Some(exports) = state.0.borrow().entity_exports.clone() {
        return Ok(exports);
    }
    let natives = [
        use_ref as NativeCallback,
        entities_revision,
        read_entities,
        read_host,
        watch_entities,
        shallow_equal_values_of,
    ]
    .map(|native| {
        NativeFunction::from_copy_closure(native)
            .to_js_function(context.realm())
            .into()
    });
    let exports = context
        .eval(boa_engine::Source::from_bytes(include_str!("entities.js")))?
        .as_callable()
        .ok_or_else(|| type_error("invalid entity hooks"))?
        .call(&JsValue::undefined(), &natives, context)?
        .as_object()
        .ok_or_else(|| type_error("invalid entity hooks"))?;
    state.0.borrow_mut().entity_exports = Some(exports.clone());
    Ok(exports)
}

/// The entity `target` names in the directory the host published, or null.
pub(crate) fn find_entity(
    kind: &str,
    target: Option<&JsValue>,
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(target) = target else {
        return Ok(JsValue::null());
    };
    let find = extract_function(&entity_exports(context)?, "find", context)?;
    let kind = JsString::from(kind).into();
    find.call(&JsValue::undefined(), &[kind, target.clone()], context)
}

/// `useWorkspace(ref, selector, equals)` over `entity`: the hook keeps what it returned while
/// the new selection equals it.
fn select_entity(
    hook: (u64, String, usize),
    (kind, target, found): (&str, &JsValue, JsValue),
    entity: JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let selected = select_changed_entity(hook, entity, args, context)?;
    let watch = extract_function(&entity_exports(context)?, "watchEntity", context)?;
    let argument = |index: usize| args.get(index).cloned().unwrap_or_default();
    let watched = [
        JsString::from(kind).into(),
        target.clone(),
        found,
        selected.clone(),
        argument(1),
        argument(2),
    ];
    watch.call(&JsValue::undefined(), &watched, context)?;
    Ok(selected)
}

fn select_changed_entity(
    (instance_id, scope, index): (u64, String, usize),
    entity: JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let function = |index: usize| {
        args.get(index)
            .and_then(JsValue::as_object)
            .and_then(JsFunction::from_object)
    };
    let selected = match function(1) {
        Some(selector) if !entity.is_null() => {
            selector.call(&JsValue::undefined(), &[entity], context)?
        }
        _ => entity,
    };
    let state = HostStateHandle::get(context)?;
    let previous = match state
        .0
        .borrow()
        .hooks
        .get(&hook_scope(instance_id, &scope))
        .and_then(|slots| slots.get(index))
    {
        Some(HookSlot::Entity { value: old }) => Some(old.clone()),
        _ => None,
    };
    if let Some(old) = previous {
        let same = match function(2) {
            Some(equals) => equals
                .call(
                    &JsValue::undefined(),
                    &[old.clone(), selected.clone()],
                    context,
                )?
                .to_boolean(),
            None => shallow_equal(&old, &selected, context)?,
        };
        if same {
            return Ok(old);
        }
    }
    set_hook_slot(
        &mut state.0.borrow_mut(),
        instance_id,
        &scope,
        index,
        HookSlot::Entity {
            value: selected.clone(),
        },
    )?;
    Ok(selected)
}

fn entity_kind(args: &[JsValue]) -> Option<&'static str> {
    let kind = args.first()?.as_string()?.to_std_string_escaped();
    let mut kinds = ["workspaces", "agents", "projects", "terminals", "hosts"].into_iter();
    kinds.find(|known| kind == *known)
}

/// `watch(kind, changed)`: the component that renders draws again once the host changes an entity
/// of the kind and `changed()` is true.
fn watch_entities(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let watch = args.get(1).and_then(JsValue::as_object);
    let watch = watch.and_then(JsFunction::from_object);
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    if let Some(id) = state.rendering.as_ref().map(|r| r.instance_id)
        && let (Some(kind), Some(watch)) = (entity_kind(args), watch)
    {
        let watches = state.entity_watches.entry(id).or_default();
        watches.push((kind, watch));
    }
    Ok(JsValue::undefined())
}

fn shallow_equal_values_of(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let argument = |index: usize| args.get(index).cloned().unwrap_or_default();
    Ok(shallow_equal(&argument(0), &argument(1), context)?.into())
}

/// Which directory a hook reads the entities of a kind from.
fn entities_revision(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    if let Some(id) = state.rendering.as_ref().map(|r| r.instance_id)
        && let Some(kind) = entity_kind(args)
    {
        state.entity_readers.entry(id).or_default().insert(kind);
        if kind == "terminals" && !std::mem::replace(&mut state.terminals_observed, true) {
            crate::types::emit_event(&state.shared, PluginUiEvent::TerminalsObserved(true));
        }
    }
    Ok(JsValue::from(state.entities_revision as f64))
}

fn read_entities(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let entities = HostStateHandle::get(context)?.0.borrow().entities.clone();
    let hosts = entities
        .hosts
        .iter()
        .map(|host| serde_json::json!(host).to_string());
    let hosts = hosts.collect();
    let object = JsObject::with_object_proto(context.intrinsics());
    for (kind, texts) in [
        ("workspaces", &entities.workspaces),
        ("agents", &entities.agents),
        ("projects", &entities.projects),
        ("terminals", &entities.terminals),
        ("hosts", &hosts),
    ] {
        let texts = texts
            .iter()
            .map(|text| JsValue::from(JsString::from(text.as_str())));
        let texts = JsArray::from_iter(texts, context);
        object.set(JsString::from(kind), texts, true, context)?;
    }
    let errors: Vec<_> = entities.terminal_errors.iter().collect();
    let errors = JsString::from(serde_json::json!(errors).to_string()).into();
    let host = JsString::from(entities.host.as_str()).into();
    Ok(JsArray::from_iter([object.into(), errors, host], context).into())
}

/// The id and label of the host this component shows.
fn read_host(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let input =
        render_input(context).ok_or_else(|| type_error("useHosts requires an active render"))?;
    let host = [input.host_id, input.host_label].map(|text| JsString::from(text.as_str()).into());
    Ok(JsArray::from_iter(host, context).into())
}

fn use_paseo(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    Ok(state
        .0
        .borrow()
        .client_paseo
        .clone()
        .map_or_else(JsValue::undefined, JsValue::from))
}

fn client_play_audio(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(JsPromise::from_result(Ok::<_, JsError>(JsValue::undefined()), context)?.into())
}

/// Upstream's `createPluginHosts`: the API of a host of `useHosts` that is online.
fn client_get_paseo_client(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let asked = args.first().and_then(JsValue::as_string);
    let asked = asked.map(|id| id.to_std_string_escaped());
    let state = HostStateHandle::get(context)?;
    let (own, paseo_hosts) = {
        let state = state.0.borrow();
        let own = Some(state.entities.host.clone()).filter(|own| !own.is_empty());
        let own = own.or_else(|| state.host.server_id());
        (own, state.paseo_hosts.clone())
    };
    let Some(asked) = asked.filter(|asked| own.as_ref().is_some_and(|own| own != asked)) else {
        return use_paseo(&JsValue::undefined(), &[], context);
    };
    let asked = [JsString::from(asked).into()];
    paseo_host_connected(&JsValue::undefined(), &asked, context)?;
    let hosts = paseo_hosts.ok_or_else(|| type_error("the plugin is starting"))?;
    let client = extract_function(&hosts, "client", context)?;
    client.call(&JsValue::undefined(), &asked, context)
}

/// Throws unless the host with the id in the arguments is online.
pub(crate) fn paseo_host_connected(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let asked = args.first().and_then(JsValue::as_string);
    let asked = asked.map(|id| id.to_std_string_escaped());
    let asked = asked.unwrap_or_default();
    let entities = HostStateHandle::get(context)?.0.borrow().entities.clone();
    let host = entities.hosts.iter().find(|host| host.server_id == asked);
    let refusal = match host.map(|host| host.status) {
        Some("online") => return Ok(JsValue::undefined()),
        Some(_) => format!("Paseo host is disconnected: {asked}"),
        None => format!("Unknown Paseo host: {asked}"),
    };
    Err(JsNativeError::error().with_message(refusal).into())
}

/// Lets go of the APIs of hosts that are no longer in the directory.
pub(crate) fn keep_paseo_hosts(context: &mut Context) -> JsResult<()> {
    let state = HostStateHandle::get(context)?;
    let (entities, hosts) = {
        let state = state.0.borrow();
        (state.entities.clone(), state.paseo_hosts.clone())
    };
    let Some(hosts) = hosts else {
        return Ok(());
    };
    let known = entities.hosts.iter();
    let known = known.map(|host| JsString::from(host.server_id.as_str()).into());
    let known = JsArray::from_iter(known, context).into();
    let keep = extract_function(&hosts, "keep", context)?;
    keep.call(&JsValue::undefined(), &[known], context)?;
    Ok(())
}

fn client_open_external_url(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    open_external_url(&JsValue::undefined(), args, context)
}

pub(crate) fn create_client_context(context: &mut Context) -> JsResult<JsObject> {
    let (paseo, paseo_hosts) = crate::client_paseo::create(context)?;
    {
        let state = HostStateHandle::get(context)?;
        let mut state = state.0.borrow_mut();
        state.client_paseo = Some(paseo.clone());
        state.paseo_hosts = Some(paseo_hosts);
    }
    let i18n = client_i18n(context);
    let sidebar_view = crate::sidebar_view::create(context)?;
    let mut client = ObjectInitializer::new(context);
    for (name, function) in [
        ("addSettingsScreen", add_settings_screen as NativeCallback),
        ("addTimelineRenderer", add_timeline_renderer),
        ("addWorkspacePanel", add_workspace_panel),
        ("addAgentPanel", add_agent_panel),
        ("addCommandCenterItem", add_command_center_item),
        ("addAttachmentSource", add_attachment_source),
        ("addComposerPill", add_composer_pill),
        ("addAction", crate::shortcuts::add_action),
        ("addSlashCommand", add_slash_command),
        ("addChatFooterItem", crate::composer::add_chat_footer_item),
        ("addSidebarView", crate::sidebar_view::add_sidebar_view),
        ("addComposerItem", crate::composer::add_composer_item),
        (
            "addNewWorkspaceItem",
            crate::composer::add_new_workspace_item,
        ),
        ("composers", crate::composer::composers),
        ("addFilePanel", crate::file_panel::add_file_panel),
        ("addSurface", add_surface),
        ("addSidebarItem", add_sidebar_item),
        ("addHeaderButton", add_header_button),
        ("addTheme", crate::themes::add_theme),
        ("addKeybinding", crate::shortcuts::add_keybinding),
        (
            "addTimelineTransformer",
            crate::timeline_transform::add_timeline_transformer,
        ),
        (
            "onNotificationOpen",
            crate::notification_open::on_notification_open,
        ),
        ("openPanel", client_open_panel),
        ("openScreen", crate::runtime::open_screen),
        ("openSettings", client_open_settings),
        ("openSurface", crate::runtime::open_surface),
        ("playAudio", client_play_audio),
        ("rpc", client_rpc),
    ] {
        client.function(
            NativeFunction::from_copy_closure(function),
            JsString::from(name),
            if matches!(name, "openPanel" | "openScreen" | "openSettings") {
                2
            } else {
                1
            },
        );
    }
    client.function(
        NativeFunction::from_copy_closure(client_subscribe),
        js_string!("subscribe"),
        3,
    );
    client.function(
        NativeFunction::from_copy_closure(|_, args, context| {
            let workspace_id = args
                .first()
                .and_then(JsValue::as_string)
                .map(|value| value.to_std_string_escaped())
                .unwrap_or_default();
            Ok(create_workspace_layout_handle(&workspace_id, context)?.into())
        }),
        js_string!("workspaceLayout"),
        1,
    );
    client.property(js_string!("paseo"), paseo, Attribute::all());
    client.property(js_string!("i18n"), i18n, Attribute::all());
    client.property(js_string!("sidebarView"), sidebar_view, Attribute::all());
    for (name, kind) in [
        ("addScreen", RegistrationKind::Screen),
        ("addSidebarHeaderItem", RegistrationKind::SidebarHeaderItem),
        ("addSidebarFooterItem", RegistrationKind::SidebarFooterItem),
        ("addSidebarFooterIcon", RegistrationKind::SidebarFooterIcon),
        (
            "addWorkspaceRowBadgeItem",
            RegistrationKind::WorkspaceRowBadgeItem,
        ),
        ("addComposerPillItem", RegistrationKind::ComposerPillItem),
    ] {
        client.function(
            NativeFunction::from_copy_closure_with_captures(register_surface, kind),
            JsString::from(name),
            1,
        );
    }
    Ok(client.build())
}

pub(crate) fn client_open_settings(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let screen_id = args
        .first()
        .and_then(JsValue::as_string)
        .map(|value| value.to_std_string_escaped())
        .unwrap_or_default();
    let (registered, shared) = {
        let handle = HostStateHandle::get(context)?;
        let state = handle.0.borrow();
        let registered = state
            .settings_screens
            .values()
            .any(|screen| screen.metadata.id == screen_id);
        (registered, state.shared.clone())
    };
    // Upstream actions.ts: `throw new Error(...)` for an id this plugin never registered.
    if !registered {
        return Err(JsNativeError::error()
            .with_message(format!(
                "Plugin settings screen is unavailable: {screen_id}"
            ))
            .into());
    }
    emit_event(&shared, PluginUiEvent::OpenSettingsRequested { screen_id });
    Ok(JsValue::undefined())
}

fn registration_object(id: u64, context: &mut Context) -> JsObject {
    let mut registration = ObjectInitializer::new(context);
    registration.function(
        NativeFunction::from_copy_closure_with_captures(registration_remove, (id,)),
        js_string!("remove"),
        0,
    );
    registration.function(
        NativeFunction::from_copy_closure_with_captures(registration_update, (id,)),
        js_string!("update"),
        1,
    );
    registration.build()
}

pub(crate) fn registration_remover(id: u64, context: &mut Context) -> JsValue {
    NativeFunction::from_copy_closure_with_captures(registration_remove, (id,))
        .to_js_function(context.realm())
        .into()
}

pub(crate) fn valid_contribution_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z'))
        && bytes.all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

pub(crate) fn required_string(
    object: &JsObject,
    name: &str,
    context: &mut Context,
) -> JsResult<String> {
    let value = object.get(JsString::from(name), context)?;
    let Some(value) = value.as_string() else {
        return Err(type_error(format!(
            "contribution field {name:?} must be a string"
        )));
    };
    let value = value.to_std_string_escaped();
    if value.is_empty() {
        return Err(type_error(format!(
            "contribution field {name:?} must not be empty"
        )));
    }
    Ok(value)
}

/// Upstream `normalizePluginText`: a trimmed string, or a `defineTranslations` message
/// resolved for presentation, which falls back to its key, like i18next.
/// Returns `None` for an empty string or any other value; callers keep their own errors.
pub(crate) fn plugin_text(value: &JsValue, context: &mut Context) -> JsResult<Option<String>> {
    if let Some(text) = value.as_string() {
        let text = text.to_std_string_escaped().trim().to_owned();
        return Ok((!text.is_empty()).then_some(text));
    }
    Ok(message_text(value, context)?
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty()))
}

/// Presents every registered label in the current language (upstream resolves them as it
/// renders). One that no longer resolves keeps its text.
pub(crate) fn relabel_contributions(context: &mut Context) -> JsResult<()> {
    let handle = HostStateHandle::get(context)?;
    let registrations: Vec<_> = handle
        .0
        .borrow()
        .registrations
        .iter()
        .map(|(id, registration)| (*id, registration.kind, registration.source.clone()))
        .collect();
    for (id, kind, source) in registrations {
        if kind == RegistrationKind::ComposerPill {
            let button = source.get(js_string!("button"), context)?.as_object();
            let pill = handle
                .0
                .borrow()
                .composer_pills
                .values()
                .find(|pill| pill.registration_id == id)
                .map(|pill| pill.metadata.clone());
            let (Some(button), Some(mut pill)) = (button, pill) else {
                continue;
            };
            relabel(&button, "title", &mut pill.title, context)?;
            if let Some(label) = &mut pill.label {
                relabel(&button, "label", label, context)?;
            }
            relabel_menu(&button, &mut pill.behavior, context)?;
            let mut state = handle.0.borrow_mut();
            if let Some(current) = state.composer_pills.get_mut(&pill.key) {
                current.metadata = pill;
            }
            continue;
        }
        if kind == RegistrationKind::SlashCommand {
            let command = handle.0.borrow().slash_commands.get(&id).map(|command| {
                let command = &command.metadata;
                (command.description.clone(), command.argument_hint.clone())
            });
            let Some((mut description, mut hint)) = command else {
                continue;
            };
            relabel(&source, "description", &mut description, context)?;
            relabel(&source, "argumentHint", &mut hint, context)?;
            if let Some(command) = handle.0.borrow_mut().slash_commands.get_mut(&id) {
                command.metadata.description = description;
                command.metadata.argument_hint = hint;
            }
            continue;
        }
        if kind == RegistrationKind::Theme {
            let theme = handle.0.borrow().themes.get(&id).cloned();
            let Some(mut theme) = theme else {
                continue;
            };
            relabel(&source, "name", &mut theme.name, context)?;
            handle.0.borrow_mut().themes.insert(id, theme);
            continue;
        }
        let mut texts = Vec::new();
        for field in ["title", "pickerTitle", "searchPlaceholder"] {
            let mut text = String::new();
            relabel(&source, field, &mut text, context)?;
            texts.push(text);
        }
        let mut texts = texts.into_iter();
        let mut state = handle.0.borrow_mut();
        let state = &mut *state;
        let title = match kind {
            RegistrationKind::Screen => {
                let screen = state.screens.get_mut(&id);
                screen.and_then(|screen| screen.metadata.title.as_mut())
            }
            RegistrationKind::SidebarHeaderItem => {
                let item = state.sidebar_header_items.get_mut(&id);
                item.map(|item| &mut item.metadata.title)
            }
            RegistrationKind::SidebarFooterItem | RegistrationKind::SidebarFooterIcon => {
                let item = state.sidebar_footer_items.get_mut(&id);
                item.map(|item| &mut item.metadata.title)
            }
            RegistrationKind::SidebarView => {
                let view = state.sidebar_views.get_mut(&id);
                view.map(|view| &mut view.metadata.title)
            }
            RegistrationKind::LegacySidebarItem => {
                let item = state.legacy_sidebar_items.get_mut(&id);
                item.map(|item| &mut item.title)
            }
            RegistrationKind::WorkspaceRowBadgeItem => {
                let item = state.workspace_row_badge_items.get_mut(&id);
                item.map(|item| &mut item.metadata.title)
            }
            RegistrationKind::ComposerPillItem => {
                let item = state.composer_pill_items.get_mut(&id);
                item.map(|item| &mut item.metadata.title)
            }
            RegistrationKind::FilePanel => {
                let panel = state.file_panels.get_mut(&id);
                panel.map(|panel| &mut panel.metadata.title)
            }
            RegistrationKind::SettingsScreen => {
                let screen = state.settings_screens.get_mut(&id);
                screen.map(|screen| &mut screen.metadata.title)
            }
            RegistrationKind::WorkspacePanel => {
                let mut panels = state.workspace_panels.values_mut();
                let panel = panels.find(|panel| panel.registration_id == id);
                panel.map(|panel| &mut panel.metadata.title)
            }
            RegistrationKind::CommandCenterItem => {
                let mut items = state.command_center_items.values_mut();
                let item = items.find(|item| item.registration_id == id);
                item.map(|item| &mut item.metadata.title)
            }
            RegistrationKind::AttachmentSource => {
                let Some(item) = state.attachment_sources.get_mut(&id) else {
                    continue;
                };
                for (label, text) in [
                    &mut item.title,
                    &mut item.picker_title,
                    &mut item.search_placeholder,
                ]
                .into_iter()
                .zip(texts)
                {
                    if !text.is_empty() {
                        *label = text;
                    }
                }
                continue;
            }
            RegistrationKind::Action => {
                let action = state.actions.get_mut(&id);
                action.map(|action| &mut action.metadata.title)
            }
            RegistrationKind::TimelineRenderer
            | RegistrationKind::ComposerPill
            | RegistrationKind::ComposerItem
            | RegistrationKind::NewWorkspaceItem
            | RegistrationKind::ChatFooterItem
            | RegistrationKind::Keybinding
            | RegistrationKind::SlashCommand
            | RegistrationKind::TimelineTransformer
            | RegistrationKind::Theme
            | RegistrationKind::NotificationOpenHandler
            | RegistrationKind::Generic => None,
        };
        if let (Some(title), Some(text)) = (title, texts.next().filter(|text| !text.is_empty())) {
            *title = text;
        }
    }
    handle.0.borrow().publish_contributions();
    Ok(())
}

/// Replaces `label` when the field holds a translation message.
fn relabel(
    source: &JsObject,
    field: &str,
    label: &mut String,
    context: &mut Context,
) -> JsResult<()> {
    let value = source.get(JsString::from(field), context)?;
    if value.is_object()
        && let Ok(Some(text)) = plugin_text(&value, context)
    {
        *label = text;
    }
    Ok(())
}

fn relabel_menu(
    owner: &JsObject,
    behavior: &mut ComposerPillBehavior,
    context: &mut Context,
) -> JsResult<()> {
    let ComposerPillBehavior::Menu { items } = behavior else {
        return Ok(());
    };
    let Some(behavior) = owner.get(js_string!("behavior"), context)?.as_object() else {
        return Ok(());
    };
    let Some(sources) = behavior.get(js_string!("items"), context)?.as_object() else {
        return Ok(());
    };
    let length = sources
        .get(js_string!("length"), context)?
        .to_length(context)?;
    for index in 0..length {
        let Some(source) = sources.get(index, context)?.as_object() else {
            continue;
        };
        let source_id = required_string(&source, "id", context)?;
        for item in &mut *items {
            if let ComposerPillMenuEntry::Item {
                id,
                title,
                behavior,
                ..
            } = item
                && id == source_id.trim()
            {
                relabel(&source, "title", title, context)?;
                relabel_menu(&source, behavior, context)?;
            }
        }
    }
    Ok(())
}

/// A required `PluginText` field (`string | PluginMessage`), resolved to its display text.
pub(crate) fn required_plugin_text(
    object: &JsObject,
    name: &str,
    context: &mut Context,
) -> JsResult<String> {
    let value = object.get(JsString::from(name), context)?;
    plugin_text(&value, context)?.ok_or_else(|| {
        type_error(format!(
            "contribution field {name:?} must be a non-empty string or a translation message"
        ))
    })
}

/// An optional `PluginText` field; `undefined`/`null` is absent and strings pass through
/// unchanged, as with `optional_string`.
fn optional_plugin_text(
    object: &JsObject,
    name: &str,
    context: &mut Context,
) -> JsResult<Option<String>> {
    let value = object.get(JsString::from(name), context)?;
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    if let Some(text) = value.as_string() {
        return Ok(Some(text.to_std_string_escaped()));
    }
    plugin_text(&value, context)?.map(Some).ok_or_else(|| {
        type_error(format!(
            "contribution field {name:?} must be a string or a translation message"
        ))
    })
}

fn optional_string(
    object: &JsObject,
    name: &str,
    context: &mut Context,
) -> JsResult<Option<String>> {
    let value = object.get(JsString::from(name), context)?;
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    let Some(value) = value.as_string() else {
        return Err(type_error(format!(
            "contribution field {name:?} must be a string"
        )));
    };
    Ok(Some(value.to_std_string_escaped()))
}

pub(crate) fn parse_icon(object: &JsObject, context: &mut Context) -> JsResult<Option<PluginIcon>> {
    let icon = object.get(js_string!("icon"), context)?;
    if icon.is_undefined() || icon.is_null() {
        return Ok(None);
    }
    if let Some(name) = icon.as_string() {
        let name = name.to_std_string_escaped();
        if name.is_empty() {
            return Err(plugin_error("contribution icon name must not be empty"));
        }
        return Ok(Some(PluginIcon::Named(name)));
    }
    let Some(icon_object) = icon.as_object() else {
        return Err(plugin_error(
            "contribution icon must be a string or an inline SVG object",
        ));
    };
    let svg = icon_object.get(js_string!("svg"), context)?;
    let Some(svg) = svg.as_string() else {
        return Err(plugin_error("inline icon must contain a string svg field"));
    };
    let svg = svg.to_std_string_escaped();
    validate_inline_svg(&svg)
        .map_err(|message| plugin_error(format!("invalid inline icon: {message}")))?;
    Ok(Some(PluginIcon::InlineSvg(svg)))
}

/// Like `parse_icon`, but an icon that is a component is accepted and left out: the host cannot
/// draw it.
pub(crate) fn parse_component_icon(
    object: &JsObject,
    context: &mut Context,
) -> JsResult<Option<PluginIcon>> {
    if let Some(icon) = object.get(js_string!("icon"), context)?.as_object()
        && (icon.is_callable() || icon.has_property(js_string!("$$typeof"), context)?)
    {
        return Ok(None);
    }
    parse_icon(object, context)
}

const MAX_INLINE_SVG_BYTES: usize = 64 * 1024;

pub(crate) fn validate_inline_svg(svg: &str) -> Result<(), String> {
    if svg.len() > MAX_INLINE_SVG_BYTES {
        return Err(format!(
            "inline SVG exceeds the {} KiB size limit",
            MAX_INLINE_SVG_BYTES / 1024
        ));
    }
    if svg.trim().is_empty() {
        return Err("inline SVG must not be empty".to_owned());
    }

    let bytes = svg.as_bytes();
    let mut position = 0;
    let mut stack: Vec<String> = Vec::new();
    let mut saw_root = false;
    while position < bytes.len() {
        if bytes[position] != b'<' {
            let end = bytes[position..]
                .iter()
                .position(|byte| *byte == b'<')
                .map(|offset| position + offset)
                .unwrap_or(bytes.len());
            let text = &svg[position..end];
            if !text.trim().is_empty() && (!saw_root || stack.is_empty()) {
                return Err("inline SVG must contain exactly one root element".to_owned());
            }
            position = end;
            continue;
        }

        if bytes[position..].starts_with(b"<!--") {
            position = find_bytes(bytes, position + 4, b"-->")
                .map(|end| end + 3)
                .ok_or_else(|| "unterminated XML comment in inline SVG".to_owned())?;
            continue;
        }
        if bytes[position..].starts_with(b"<?") {
            position = find_bytes(bytes, position + 2, b"?>")
                .map(|end| end + 2)
                .ok_or_else(|| {
                    "unterminated XML processing instruction in inline SVG".to_owned()
                })?;
            continue;
        }
        if bytes[position..].starts_with(b"<![CDATA[") {
            if !saw_root || stack.is_empty() {
                return Err("CDATA is not allowed outside the inline SVG root".to_owned());
            }
            position = find_bytes(bytes, position + 9, b"]]>")
                .map(|end| end + 3)
                .ok_or_else(|| "unterminated CDATA section in inline SVG".to_owned())?;
            continue;
        }
        if bytes[position..].starts_with(b"<!") {
            return Err(
                "inline SVG must not contain a doctype or XML entity declarations".to_owned(),
            );
        }

        if saw_root && stack.is_empty() {
            return Err("inline SVG must not contain content after the root element".to_owned());
        }
        if bytes.get(position + 1) == Some(&b'/') {
            let (name, next) = parse_svg_end_tag(svg, position)?;
            let Some(open) = stack.pop() else {
                return Err(format!(
                    "closing element </{name}> has no matching open element"
                ));
            };
            if open != name {
                return Err(format!("closing element </{name}> does not match <{open}>"));
            }
            position = next;
            continue;
        }

        let (name, self_closing, next) = parse_svg_start_tag(svg, position)?;
        if !saw_root {
            if name != "svg" {
                return Err(format!("inline SVG root must be <svg>, not <{name}>"));
            }
            saw_root = true;
        }
        let lowercase = name.to_ascii_lowercase();
        let local_name = lowercase.rsplit(':').next().unwrap_or(lowercase.as_str());
        if matches!(local_name, "script" | "style" | "foreignobject") {
            return Err(format!("inline SVG must not contain <{name}> elements"));
        }
        if !self_closing {
            stack.push(name);
        }
        position = next;
    }

    if !saw_root {
        return Err("inline SVG root must be <svg>".to_owned());
    }
    if let Some(open) = stack.last() {
        return Err(format!("inline SVG element <{open}> is not closed"));
    }
    Ok(())
}

fn find_bytes(bytes: &[u8], start: usize, needle: &[u8]) -> Option<usize> {
    bytes
        .get(start..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| start + offset)
}

fn parse_svg_end_tag(svg: &str, start: usize) -> Result<(String, usize), String> {
    let bytes = svg.as_bytes();
    let end = bytes[start..]
        .iter()
        .position(|byte| *byte == b'>')
        .map(|offset| start + offset)
        .ok_or_else(|| "unterminated closing element in inline SVG".to_owned())?;
    let content = &svg[start + 2..end];
    let name_end = content.find(char::is_whitespace).unwrap_or(content.len());
    let name = &content[..name_end];
    if name.is_empty() || !content[name_end..].trim().is_empty() {
        return Err("malformed closing element in inline SVG".to_owned());
    }
    if !name.bytes().all(is_svg_name_byte) {
        return Err(format!("invalid element name {name:?} in inline SVG"));
    }
    Ok((name.to_owned(), end + 1))
}

fn parse_svg_start_tag(svg: &str, start: usize) -> Result<(String, bool, usize), String> {
    let bytes = svg.as_bytes();
    let mut quote = None;
    let mut end = None;
    for (offset, byte) in bytes.iter().enumerate().skip(start + 1) {
        let byte = *byte;
        match (quote, byte) {
            (None, b'"' | b'\'') => quote = Some(byte),
            (Some(active), _) if active == byte => quote = None,
            (None, b'>') => {
                end = Some(offset);
                break;
            }
            _ => {}
        }
    }
    let end = end.ok_or_else(|| "unterminated start element in inline SVG".to_owned())?;
    let content = &bytes[start + 1..end];
    let mut content_end = content.len();
    while content_end > 0 && content[content_end - 1].is_ascii_whitespace() {
        content_end -= 1;
    }
    let self_closing = content_end > 0 && content[content_end - 1] == b'/';
    if self_closing {
        content_end -= 1;
    }
    let name_end = content
        .iter()
        .position(|byte| !is_svg_name_byte(*byte))
        .unwrap_or(content.len())
        .min(content_end);
    if name_end == 0 {
        return Err("malformed start element in inline SVG".to_owned());
    }
    let name = std::str::from_utf8(&content[..name_end])
        .map_err(|_| "element names in inline SVG must be valid UTF-8".to_owned())?
        .to_owned();
    validate_svg_attributes(&content[name_end..content_end])?;
    Ok((name, self_closing, end + 1))
}

fn is_svg_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.')
}

fn validate_svg_attributes(input: &[u8]) -> Result<(), String> {
    let mut position = 0;
    while position < input.len() {
        while position < input.len() && input[position].is_ascii_whitespace() {
            position += 1;
        }
        if position >= input.len() {
            break;
        }
        let name_start = position;
        while position < input.len() && is_svg_name_byte(input[position]) {
            position += 1;
        }
        if name_start == position {
            return Err("malformed attribute in inline SVG".to_owned());
        }
        let name = std::str::from_utf8(&input[name_start..position])
            .map_err(|_| "attribute names in inline SVG must be valid UTF-8".to_owned())?;
        while position < input.len() && input[position].is_ascii_whitespace() {
            position += 1;
        }
        let mut value = "";
        if position < input.len() && input[position] == b'=' {
            position += 1;
            while position < input.len() && input[position].is_ascii_whitespace() {
                position += 1;
            }
            if position >= input.len() || !matches!(input[position], b'"' | b'\'') {
                return Err(format!(
                    "attribute {name:?} in inline SVG must use a quoted value"
                ));
            }
            let quote = input[position];
            position += 1;
            let value_start = position;
            while position < input.len() && input[position] != quote {
                position += 1;
            }
            if position >= input.len() {
                return Err(format!(
                    "attribute {name:?} in inline SVG has an unterminated value"
                ));
            }
            value = std::str::from_utf8(&input[value_start..position])
                .map_err(|_| "attribute values in inline SVG must be valid UTF-8".to_owned())?;
            position += 1;
        }
        validate_svg_attribute(name, value)?;
    }
    Ok(())
}

fn validate_svg_attribute(name: &str, value: &str) -> Result<(), String> {
    let lowercase = name.to_ascii_lowercase();
    if lowercase.starts_with("on") {
        return Err(format!(
            "inline SVG must not contain event handler attribute {name:?}"
        ));
    }
    let local_name = lowercase.rsplit(':').next().unwrap_or(lowercase.as_str());
    if local_name == "href" {
        let compact = compact_url(value);
        if compact.starts_with("javascript:") {
            return Err("inline SVG must not contain javascript: hrefs".to_owned());
        }
        if !value.starts_with('#') {
            return Err(format!(
                "inline SVG href {value:?} is external; only fragment hrefs are allowed"
            ));
        }
    }
    validate_svg_url_references(value)?;
    Ok(())
}

fn compact_url(value: &str) -> String {
    decode_xml_entities(value)
        .chars()
        .filter(|character| !character.is_whitespace() && !character.is_control())
        .flat_map(char::to_lowercase)
        .collect()
}

fn decode_xml_entities(value: &str) -> String {
    let mut decoded = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(ampersand) = rest.find('&') {
        decoded.push_str(&rest[..ampersand]);
        let after_ampersand = &rest[ampersand + 1..];
        if let Some(end) = after_ampersand.find(';') {
            let entity = &after_ampersand[..end];
            let replacement = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => decode_numeric_xml_entity(entity),
            };
            if let Some(replacement) = replacement {
                decoded.push(replacement);
                rest = &after_ampersand[end + 1..];
                continue;
            }
        }
        decoded.push('&');
        rest = after_ampersand;
    }
    decoded.push_str(rest);
    decoded
}

fn decode_numeric_xml_entity(entity: &str) -> Option<char> {
    let (digits, radix) = if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        (hex, 16)
    } else {
        let decimal = entity.strip_prefix('#')?;
        (decimal, 10)
    };
    u32::from_str_radix(digits, radix)
        .ok()
        .and_then(char::from_u32)
}

fn validate_svg_url_references(value: &str) -> Result<(), String> {
    let lowercase = value.to_ascii_lowercase();
    if lowercase.contains("@import") {
        return Err("inline SVG CSS must not import external resources".to_owned());
    }
    let mut search = 0;
    while let Some(offset) = lowercase[search..].find("url(") {
        let url_start = search + offset + 4;
        let Some(close) = lowercase[url_start..].find(')') else {
            return Err("inline SVG contains an unterminated url() reference".to_owned());
        };
        let url_end = url_start + close;
        let url = value[url_start..url_end]
            .trim()
            .trim_matches(|character| character == '"' || character == '\'')
            .trim();
        if compact_url(url).starts_with("javascript:") {
            return Err("inline SVG must not contain javascript: url() references".to_owned());
        }
        if !url.starts_with('#') && !compact_url(url).starts_with("data:") {
            return Err(format!(
                "inline SVG url() reference {url:?} is external; only fragment and embedded data references are allowed"
            ));
        }
        search = url_end + 1;
    }
    Ok(())
}

fn extract_function(object: &JsObject, name: &str, context: &mut Context) -> JsResult<JsFunction> {
    let value = object.get(JsString::from(name), context)?;
    let Some(object) = value.as_object() else {
        return Err(type_error(format!(
            "contribution field {name:?} must be callable"
        )));
    };
    JsFunction::from_object(object)
        .ok_or_else(|| type_error(format!("contribution field {name:?} must be callable")))
}

fn validate_panel(
    source: &JsObject,
    panel_context: String,
    context: &mut Context,
) -> JsResult<Option<(WorkspacePanelContribution, JsFunction)>> {
    let kind = RegistrationKind::WorkspacePanel;
    let id = kind.id(source, context)?;
    let title = kind.title(&id, source, context)?;
    let icon = parse_icon(source, context)?;
    let locations_value = source.get(js_string!("locations"), context)?;
    let mut locations = Vec::new();
    if locations_value.is_undefined() {
        locations.push("workspace".to_owned());
    } else {
        let none = || {
            plugin_error(format!(
                "Workspace panel {id} must support at least one location"
            ))
        };
        let array = locations_value.as_object().filter(JsObject::is_array);
        let array = array.ok_or_else(none)?;
        let length = array
            .get(js_string!("length"), context)?
            .to_length(context)?;
        if length == 0 {
            return Err(none());
        }
        for index in 0..length {
            let value = array.get(index, context)?;
            let location = value.as_string().ok_or_else(|| {
                plugin_error(format!("Workspace panel {id} has invalid location"))
            })?;
            let location = location.to_std_string_escaped();
            if locations.contains(&location) {
                return Err(plugin_error(format!(
                    "Workspace panel {id} has duplicate locations"
                )));
            }
            locations.push(location);
        }
        let known = |location: &String| matches!(location.as_str(), "workspace" | "explorer");
        let (known, unknown): (Vec<_>, Vec<_>) = locations.into_iter().partition(known);
        locations = known;
        if !unknown.is_empty() {
            let message = format!(
                "[Plugins] Workspace panel {id} ignored unsupported locations: {}",
                unknown.join(", ")
            );
            emit_console(
                &[JsString::from(message).into()],
                ConsoleStream::Stderr,
                context,
            )?;
        }
        if locations.is_empty() {
            warn_skipped(
                &format!("workspace panel {id}: no supported locations"),
                context,
            )?;
            return Ok(None);
        }
    }
    let min_width = panel_min_width(source, &format!("Workspace panel {id}"), context)?;
    let component =
        extract_function(source, "Component", context).map_err(|_| kind.not_a_component(&id))?;
    let component = crate::file_panel::wrap("workspacePanel", component.into(), context)?;
    Ok(Some((
        WorkspacePanelContribution {
            id,
            title,
            icon,
            context: panel_context,
            locations,
            min_width,
        },
        component,
    )))
}

pub(crate) fn panel_min_width(
    source: &JsObject,
    label: &str,
    context: &mut Context,
) -> JsResult<Option<u32>> {
    let value = source.get(js_string!("minWidth"), context)?;
    if value.is_undefined() {
        return Ok(None);
    }
    value
        .as_number()
        .filter(|width| width.is_finite() && *width > 0.)
        .map(|width| Some(width.ceil() as u32))
        .ok_or_else(|| plugin_error(format!("{label} minWidth must be a positive finite number")))
}

fn validate_command_center_item(
    source: &JsObject,
    context: &mut Context,
) -> JsResult<Option<(CommandCenterItemContribution, Option<JsFunction>)>> {
    let kind = RegistrationKind::CommandCenterItem;
    let id = kind.id(source, context)?;
    let keywords = source.get(js_string!("keywords"), context)?;
    let keywords = match keywords.to_json(context)? {
        Some(serde_json::Value::Array(words)) => words,
        _ => Vec::new(),
    };
    let keywords = keywords
        .iter()
        .filter_map(|word| Some(word.as_str()?.trim().to_owned()))
        .filter(|word| !word.is_empty())
        .collect();
    let action = source.get(js_string!("action"), context)?;
    if !action.is_undefined() {
        for field in ["onSelect", "title", "icon", "context"] {
            if source.has_property(JsString::from(field), context)? {
                return Err(plugin_error(format!(
                    "Command Center item {id} runs an action, so it takes its title, icon and \
                     context from the action and has no onSelect"
                )));
            }
        }
        let action = match crate::shortcuts::known_action(&action, context)? {
            crate::shortcuts::KnownAction::Registered(action) => action,
            crate::shortcuts::KnownAction::Skipped(action) => {
                let what = format!("Command Center item {id} for skipped action \"{action}\"");
                warn_skipped(&what, context)?;
                return Ok(None);
            }
        };
        let item = CommandCenterItemContribution {
            id,
            title: String::new(),
            icon: None,
            context: String::new(),
            action: Some(action),
            keywords,
        };
        return Ok(Some((item, None)));
    }
    let title = kind.title(&id, source, context)?;
    let icon = parse_icon(source, context)?;
    let context_value = optional_string(source, "context", context)
        .ok()
        .flatten()
        .ok_or_else(|| plugin_error(format!("Command Center item {id} has invalid context")))?;
    if !matches!(context_value.as_str(), "workspace" | "agent" | "global") {
        let what = format!("Command Center item {id}: unsupported context \"{context_value}\"");
        warn_skipped(&what, context)?;
        return Ok(None);
    }
    let on_select = extract_function(source, "onSelect", context)
        .map_err(|_| plugin_error(format!("Command Center item {id} has no callback")))?;
    let item = CommandCenterItemContribution {
        id,
        title,
        icon,
        context: context_value,
        action: None,
        keywords,
    };
    Ok(Some((item, Some(on_select))))
}

fn validate_button(
    source: &JsObject,
    header: bool,
    registration_id: u64,
    runtime_generation: u64,
    context: &mut Context,
) -> JsResult<Option<ComposerPillRegistration>> {
    let id = RegistrationKind::ComposerPill.id(source, context)?;
    let mut target = |field, missing: &str| {
        let value = required_string(source, field, context).unwrap_or_default();
        if value.trim().is_empty() {
            return Err(plugin_error(missing));
        }
        Ok(value.trim().to_owned())
    };
    let agent_id = if header {
        String::new()
    } else {
        target("agentId", "Plugin composer pill needs an agent")?
    };
    let workspace_id = target("workspaceId", "Plugin button needs a workspace")?;
    let button = source.get(js_string!("button"), context)?;
    let Some(button) = button.as_object() else {
        return Err(type_error("a plugin button requires a button object"));
    };
    let title = required_plugin_text(&button, "title", context)
        .map_err(|_| plugin_error("Plugin button needs title"))?;
    let icon = parse_component_icon(&button, context)?;
    let icon_value = button.get(js_string!("icon"), context)?;
    let icon_component = if icon.is_none() {
        component_function(&icon_value, context)?
    } else {
        None
    };
    let label = optional_plugin_text(&button, "label", context)?;
    let hidden = !optional_button_flag(&button, "visible", true, context)?;
    let disabled = optional_button_flag(&button, "disabled", false, context)?;
    let Some((behavior, handlers)) = validate_pill_behavior(&button, context)? else {
        return Ok(None);
    };
    let key = format!("pill-{runtime_generation}-{registration_id}");
    Ok(Some(ComposerPillRegistration {
        registration_id,
        metadata: ComposerPillContribution {
            key,
            id,
            workspace_id,
            agent_id,
            order: 0,
            title,
            icon,
            component_icon: icon_component.is_some(),
            icon_revision: 0,
            label,
            hidden,
            disabled,
            pending: false,
            behavior,
        },
        icon: icon_component,
        behavior: handlers,
    }))
}

fn optional_button_flag(
    object: &JsObject,
    name: &str,
    fallback: bool,
    context: &mut Context,
) -> JsResult<bool> {
    let value = object.get(JsString::from(name), context)?;
    if value.is_undefined() {
        return Ok(fallback);
    }
    value
        .as_boolean()
        .ok_or_else(|| plugin_error("Plugin button visibility and disabled state must be booleans"))
}

/// Upstream `validateBehavior`: `None` for a behavior kind this host does not know, which skips
/// the button (or its menu item) with a warning.
fn validate_pill_behavior(
    owner: &JsObject,
    context: &mut Context,
) -> JsResult<Option<(ComposerPillBehavior, PillBehavior)>> {
    let behavior = owner
        .get(js_string!("behavior"), context)?
        .as_object()
        .ok_or_else(|| plugin_error("Invalid plugin button behavior"))?;
    let kind = required_string(&behavior, "kind", context)
        .map_err(|_| plugin_error("Invalid plugin button behavior"))?;
    match kind.as_str() {
        "action" => {
            let on_press = extract_function(&behavior, "onPress", context)
                .map_err(|_| plugin_error("Plugin button action needs onPress"))?;
            Ok(Some((
                ComposerPillBehavior::Action,
                PillBehavior::Action(on_press),
            )))
        }
        "popover" => {
            let content = behavior.get(js_string!("Content"), context)?;
            let content = component_function(&content, context)?
                .ok_or_else(|| plugin_error("Plugin button popover needs Content"))?;
            Ok(Some((
                ComposerPillBehavior::Popover,
                PillBehavior::Popover(content),
            )))
        }
        "menu" => {
            let source = behavior
                .get(js_string!("items"), context)?
                .as_object()
                .filter(JsObject::is_array)
                .ok_or_else(|| plugin_error("Plugin button menu needs items"))?;
            let length = source
                .get(js_string!("length"), context)?
                .to_length(context)?;
            let mut seen = BTreeSet::new();
            let mut items = Vec::new();
            let mut handlers = Vec::new();
            for index in 0..length {
                let item = source
                    .get(index, context)?
                    .as_object()
                    .ok_or_else(|| plugin_error("Invalid plugin button menu entry"))?;
                let id = item.get(js_string!("id"), context)?;
                let known = id.as_string().map(|id| id.to_std_string_escaped());
                let known = known.unwrap_or_default().trim().to_owned();
                if known.is_empty() {
                    return Err(plugin_error(format!(
                        "Invalid plugin button menu item id: {}",
                        id.to_string(context)?.to_std_string_escaped()
                    )));
                }
                let id = known;
                if !seen.insert(id.clone()) {
                    return Err(plugin_error(format!(
                        "Duplicate plugin button menu item: {id}"
                    )));
                }
                let kind = required_string(&item, "kind", context)
                    .map_err(|_| plugin_error("Invalid plugin button menu entry"))?;
                match kind.as_str() {
                    "separator" => items.push(ComposerPillMenuEntry::Separator { id }),
                    "item" => {
                        let Some((behavior, handler)) = validate_pill_behavior(&item, context)?
                        else {
                            continue;
                        };
                        let icon = parse_component_icon(&item, context)?;
                        let drawn = if icon.is_none() {
                            let icon = item.get(js_string!("icon"), context)?;
                            component_function(&icon, context)?
                        } else {
                            None
                        };
                        items.push(ComposerPillMenuEntry::Item {
                            title: required_plugin_text(&item, "title", context)
                                .map_err(|_| plugin_error("Plugin button needs menu item title"))?,
                            icon,
                            component_icon: drawn.is_some(),
                            hidden: !optional_button_flag(&item, "visible", true, context)?,
                            disabled: optional_button_flag(&item, "disabled", false, context)?,
                            id: id.clone(),
                            behavior,
                        });
                        handlers.push(PillMenuItem {
                            id,
                            icon: drawn,
                            behavior: handler,
                        });
                    }
                    kind => warn_skipped(
                        &format!("plugin button menu entry {id}: unsupported kind {kind:?}"),
                        context,
                    )?,
                }
            }
            Ok(Some((
                ComposerPillBehavior::Menu { items },
                PillBehavior::Menu(handlers),
            )))
        }
        kind => {
            warn_skipped(
                &format!("plugin button: unsupported behavior kind {kind:?}"),
                context,
            )?;
            Ok(None)
        }
    }
}

pub(crate) fn warn_skipped(what: &str, context: &mut Context) -> JsResult<()> {
    let message = JsString::from(format!("[Plugins] Skipping {what}"));
    emit_console(&[message.into()], ConsoleStream::Stderr, context).map(|_| ())
}

pub(crate) fn ensure_unique_contribution(
    state: &PluginClientHostState,
    kind: RegistrationKind,
    id: &str,
) -> JsResult<()> {
    let duplicate = match kind {
        RegistrationKind::Screen => state.screens.values().any(|r| r.metadata.id == id),
        // Both kinds of item share the header's ids.
        RegistrationKind::SidebarHeaderItem | RegistrationKind::LegacySidebarItem => {
            state
                .sidebar_header_items
                .values()
                .any(|r| r.metadata.id == id)
                || state.legacy_sidebar_items.values().any(|r| r.id == id)
        }
        // Rows and icons share the footer's ids.
        RegistrationKind::SidebarFooterItem | RegistrationKind::SidebarFooterIcon => state
            .sidebar_footer_items
            .values()
            .any(|r| r.metadata.id == id),
        RegistrationKind::SidebarView => state.sidebar_views.values().any(|r| r.metadata.id == id),
        RegistrationKind::WorkspaceRowBadgeItem => state
            .workspace_row_badge_items
            .values()
            .any(|r| r.metadata.id == id),
        RegistrationKind::ComposerPillItem => state
            .composer_pill_items
            .values()
            .any(|r| r.metadata.id == id),
        RegistrationKind::ComposerItem => state.composer_items.values().any(|r| r.metadata == id),
        RegistrationKind::NewWorkspaceItem => {
            state.new_workspace_items.values().any(|r| r.metadata == id)
        }
        RegistrationKind::ChatFooterItem => {
            state.chat_footer_items.values().any(|r| r.metadata == id)
        }
        RegistrationKind::FilePanel => state.file_panels.values().any(|r| r.metadata.id == id),
        RegistrationKind::WorkspacePanel => state.workspace_panels.contains_key(id),
        RegistrationKind::CommandCenterItem => state.command_center_items.contains_key(id),
        RegistrationKind::SettingsScreen => {
            state.settings_screens.values().any(|s| s.metadata.id == id)
        }
        RegistrationKind::SlashCommand => {
            let mut commands = state.slash_commands.values();
            commands.any(|command| command.metadata.name == id)
        }
        RegistrationKind::AttachmentSource => {
            state.attachment_sources.values().any(|item| item.id == id)
        }
        RegistrationKind::TimelineRenderer => state.timeline_renderers.contains_key(id),
        RegistrationKind::TimelineTransformer => {
            let mut transformers = state.timeline_transformers.values();
            transformers.any(|transformer| transformer.id == id)
        }
        RegistrationKind::Theme => state.themes.values().any(|theme| theme.id == id),
        RegistrationKind::ComposerPill
        | RegistrationKind::Action
        | RegistrationKind::Keybinding
        | RegistrationKind::NotificationOpenHandler
        | RegistrationKind::Generic => false,
    };
    if duplicate {
        return Err(plugin_error(format!("Duplicate {}: {id}", kind.name())));
    }
    Ok(())
}

fn add_settings_screen(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("addSettingsScreen expects a registration object"))?;
    let kind = RegistrationKind::SettingsScreen;
    let id = kind.id(&source, context)?;
    let title_value = source.get(js_string!("title"), context)?;
    let Some(title) = plugin_text(&title_value, context)? else {
        return Err(plugin_error(format!("Invalid settings screen: {id}")));
    };
    let icon = parse_icon(&source, context)?;
    let field = if source.has_property(js_string!("Component"), context)? {
        "Component"
    } else {
        "component"
    };
    let component = extract_function(&source, field, context)?;
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    ensure_unique_contribution(&state, kind, &id)?;
    let registration_id = state.allocate_registration_id();
    state.settings_screens.insert(
        registration_id,
        ComponentRegistration {
            registration_id,
            metadata: SettingsScreenContribution { id, title, icon },
            component,
        },
    );
    state
        .registrations
        .insert(registration_id, Registration { kind, source });
    state.publish_contributions();
    Ok(registration_remover(registration_id, context))
}

fn add_timeline_renderer(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("addTimelineRenderer expects a registration object"))?;
    let kind = contribution_id(&source, "kind", "timeline renderer kind", context)?;
    let version = source
        .get(js_string!("version"), context)?
        .as_number()
        .filter(|n| *n >= 1.0 && n.fract() == 0.0 && *n < u64::MAX as f64)
        .ok_or_else(|| plugin_error(format!("Timeline renderer {kind} has invalid version")))?
        as u64;
    let key = format!("{kind}/{version}");
    let state = HostStateHandle::get(context)?;
    ensure_unique_contribution(&state.0.borrow(), RegistrationKind::TimelineRenderer, &key)?;
    let no_schema = || plugin_error(format!("Timeline renderer {key} has no schema"));
    let schema = source
        .get(js_string!("schema"), context)?
        .as_object()
        .ok_or_else(no_schema)?;
    if !schema.get(js_string!("safeParse"), context)?.is_callable() {
        return Err(no_schema());
    }
    let component = extract_function(&source, "Component", context)
        .map_err(|_| plugin_error(format!("Timeline renderer {key} is not a component")))?;
    let mut state = state.0.borrow_mut();
    let registration_id = state.allocate_registration_id();
    state.timeline_renderers.insert(
        key,
        TimelineRenderer {
            registration_id,
            metadata: TimelineRendererRegistration { kind, version },
            schema,
            component,
        },
    );
    state.registrations.insert(
        registration_id,
        Registration {
            kind: RegistrationKind::TimelineRenderer,
            source,
        },
    );
    state.publish_contributions();
    Ok(registration_remover(registration_id, context))
}

fn add_workspace_panel(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let Some(source) = value.as_object() else {
        return Err(type_error(
            "addWorkspacePanel expects a registration object",
        ));
    };
    let value = source.get(js_string!("context"), context)?;
    let panel_context = if value.is_undefined() {
        "workspace".to_owned()
    } else {
        value
            .as_string()
            .ok_or_else(|| {
                let id = source.get(js_string!("id"), context);
                let id = id.unwrap_or_default().display().to_string();
                plugin_error(format!(
                    "Workspace panel {} has invalid context",
                    id.trim_matches('"')
                ))
            })?
            .to_std_string_escaped()
    };
    if !matches!(panel_context.as_str(), "workspace" | "agent") {
        let id = source.get(js_string!("id"), context)?.to_string(context)?;
        let message = format!(
            "[Plugins] Skipping workspace panel {}: unsupported context {panel_context:?}",
            id.to_std_string_escaped()
        );
        emit_console(
            &[JsString::from(message).into()],
            ConsoleStream::Stderr,
            context,
        )?;
        return Ok(crate::shortcuts::nothing_registered(context));
    }
    register_panel(source, panel_context, context)
}

fn add_agent_panel(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("addAgentPanel expects a registration object"))?;
    register_panel(source, "agent".to_owned(), context)
}

fn register_panel(
    source: JsObject,
    panel_context: String,
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some((metadata, component)) = validate_panel(&source, panel_context, context)? else {
        return Ok(crate::shortcuts::nothing_registered(context));
    };
    let state = HostStateHandle::get(context)?;
    let id = {
        let mut state = state.0.borrow_mut();
        ensure_unique_contribution(&state, RegistrationKind::WorkspacePanel, &metadata.id)?;
        let registration_id = state.allocate_registration_id();
        let key = metadata.id.clone();
        state.workspace_panels.insert(
            key,
            ComponentRegistration {
                registration_id,
                metadata,
                component,
            },
        );
        state.registrations.insert(
            registration_id,
            Registration {
                kind: RegistrationKind::WorkspacePanel,
                source,
            },
        );
        state.publish_contributions();
        registration_id
    };
    Ok(registration_remover(id, context))
}

fn add_command_center_item(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let Some(source) = value.as_object() else {
        return Err(type_error(
            "addCommandCenterItem expects a registration object",
        ));
    };
    let Some((metadata, on_select)) = validate_command_center_item(&source, context)? else {
        return Ok(crate::shortcuts::nothing_registered(context));
    };
    let state = HostStateHandle::get(context)?;
    let id = {
        let mut state = state.0.borrow_mut();
        ensure_unique_contribution(&state, RegistrationKind::CommandCenterItem, &metadata.id)?;
        let registration_id = state.allocate_registration_id();
        state.command_center_items.insert(
            metadata.id.clone(),
            CommandCenterRegistration {
                registration_id,
                metadata,
                on_select,
            },
        );
        state.registrations.insert(
            registration_id,
            Registration {
                kind: RegistrationKind::CommandCenterItem,
                source,
            },
        );
        state.publish_contributions();
        registration_id
    };
    Ok(registration_remover(id, context))
}

fn add_attachment_source(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("addAttachmentSource expects a registration object"))?;
    let kind = RegistrationKind::AttachmentSource;
    let id = kind.id(&source, context)?;
    let no_search = || plugin_error(format!("Attachment source {id} has no search RPC"));
    let search = source.get(js_string!("search"), context)?;
    let search = search.as_object().ok_or_else(no_search)?;
    let method = required_string(&search, "name", context).map_err(|_| no_search())?;
    let method = method.trim().to_owned();
    if !valid_rpc_name(&method) {
        return Err(type_error(format!("Invalid plugin RPC method: {method}")));
    }
    let output = search.get(js_string!("output"), context)?;
    let output = (!output.is_undefined())
        .then(|| schema_shape_from_value(&output).map_err(type_error))
        .transpose()?;
    let mut label = |key, name| {
        let value = source.get(JsString::from(key), context)?;
        plugin_text(&value, context)?
            .ok_or_else(|| plugin_error(format!("Attachment source {id} has no {name}")))
    };
    let metadata = AttachmentSourceContribution {
        output,
        title: label("title", "title")?,
        picker_title: label("pickerTitle", "picker title")?,
        search_placeholder: label("searchPlaceholder", "search placeholder")?,
        id,
        icon: parse_icon(&source, context)?,
        method,
    };
    let state = HostStateHandle::get(context)?;
    let registration_id = {
        let mut state = state.0.borrow_mut();
        ensure_unique_contribution(&state, kind, &metadata.id)?;
        let registration_id = state.allocate_registration_id();
        state.attachment_sources.insert(registration_id, metadata);
        state
            .registrations
            .insert(registration_id, Registration { kind, source });
        state.publish_contributions();
        registration_id
    };
    Ok(registration_remover(registration_id, context))
}

fn add_composer_pill(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    add_button(args, false, context)
}

/// Upstream `PluginButtonStore`, which holds header buttons and composer pills alike.
fn add_button(args: &[JsValue], header: bool, context: &mut Context) -> JsResult<JsValue> {
    let source = args.first().and_then(JsValue::as_object).ok_or_else(|| {
        let name = if header {
            "addHeaderButton"
        } else {
            "addComposerPill"
        };
        type_error(format!("{name} expects a registration object"))
    })?;
    let state = HostStateHandle::get(context)?;
    let (registration_id, runtime_generation) = {
        let mut state = state.0.borrow_mut();
        (state.allocate_registration_id(), state.runtime_generation)
    };
    let Some(mut pill) = validate_button(
        &source,
        header,
        registration_id,
        runtime_generation,
        context,
    )?
    else {
        // Nothing was registered, so the handle's `update` and `remove` do nothing.
        return Ok(registration_object(registration_id, context).into());
    };
    {
        let mut state = state.0.borrow_mut();
        if state.composer_pills.values().any(|existing| {
            existing.metadata.id == pill.metadata.id
                && existing.metadata.workspace_id == pill.metadata.workspace_id
                && existing.metadata.agent_id == pill.metadata.agent_id
        }) {
            let id = &pill.metadata.id;
            return Err(plugin_error(format!("Duplicate plugin button: {id}")));
        }
        pill.metadata.order = NEXT_BUTTON_ORDER.fetch_add(1, Ordering::Relaxed);
        state.composer_pills.insert(pill.metadata.key.clone(), pill);
        state.registrations.insert(
            registration_id,
            Registration {
                kind: RegistrationKind::ComposerPill,
                source,
            },
        );
        state.publish_composer_pills();
    }
    Ok(registration_object(registration_id, context).into())
}

fn registration_remove(
    _this: &JsValue,
    _args: &[JsValue],
    (id,): &(u64,),
    context: &mut Context,
) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    remove_registration(&state, *id);
    Ok(JsValue::undefined())
}

pub(crate) fn remove_registration(state: &HostStateHandle, id: u64) {
    let mut state = state.0.borrow_mut();
    let Some(registration) = state.registrations.remove(&id) else {
        return;
    };
    match registration.kind {
        RegistrationKind::WorkspacePanel
        | RegistrationKind::TimelineRenderer
        | RegistrationKind::Screen
        | RegistrationKind::SidebarHeaderItem
        | RegistrationKind::SidebarFooterItem
        | RegistrationKind::SidebarFooterIcon
        | RegistrationKind::SidebarView
        | RegistrationKind::LegacySidebarItem
        | RegistrationKind::WorkspaceRowBadgeItem
        | RegistrationKind::ComposerPillItem
        | RegistrationKind::ComposerItem
        | RegistrationKind::NewWorkspaceItem
        | RegistrationKind::ChatFooterItem
        | RegistrationKind::FilePanel
        | RegistrationKind::SettingsScreen => {
            state.screens.remove(&id);
            state.file_panels.remove(&id);
            state.composer_items.remove(&id);
            state.new_workspace_items.remove(&id);
            state.chat_footer_items.remove(&id);
            state.composer_pill_items.remove(&id);
            state.sidebar_header_items.remove(&id);
            state.sidebar_footer_items.remove(&id);
            state.sidebar_views.remove(&id);
            state.legacy_sidebar_items.remove(&id);
            state.workspace_row_badge_items.remove(&id);
            state
                .timeline_renderers
                .retain(|_, renderer| renderer.registration_id != id);
            state
                .workspace_panels
                .retain(|_, panel| panel.registration_id != id);
            state.settings_screens.remove(&id);
            unmount_registration(&mut state, id);
        }
        RegistrationKind::CommandCenterItem => {
            state
                .command_center_items
                .retain(|_, item| item.registration_id != id);
        }
        RegistrationKind::SlashCommand => {
            state.slash_commands.remove(&id);
        }
        RegistrationKind::TimelineTransformer => {
            state.timeline_transformers.remove(&id);
        }
        RegistrationKind::Theme => {
            state.themes.remove(&id);
        }
        RegistrationKind::AttachmentSource => {
            state.attachment_sources.remove(&id);
        }
        RegistrationKind::Action | RegistrationKind::Keybinding => {
            state.actions.remove(&id);
            state.skipped_actions.remove(&id);
            state.keybindings.remove(&id);
        }
        RegistrationKind::ComposerPill => {
            state
                .composer_pills
                .retain(|_, pill| pill.registration_id != id);
            unmount_registration(&mut state, id);
            state.publish_composer_pills();
            return;
        }
        RegistrationKind::NotificationOpenHandler | RegistrationKind::Generic => {}
    }
    state.publish_contributions();
}

fn unmount_registration(state: &mut PluginClientHostState, id: u64) {
    let instances = state
        .instances
        .values()
        .filter(|instance| instance.registration_id == id)
        .map(|instance| instance.id)
        .collect::<Vec<_>>();
    for instance_id in instances {
        state.unmount_instance(instance_id);
    }
}

fn copy_own_properties(
    source: &JsObject,
    destination: &JsObject,
    context: &mut Context,
) -> JsResult<()> {
    for key in source.own_property_keys(context)? {
        let value = source.get(key.clone(), context)?;
        destination.create_data_property_or_throw(key, value, context)?;
    }
    Ok(())
}

fn merge_object_properties(
    base: &JsObject,
    patch: &JsObject,
    context: &mut Context,
) -> JsResult<JsObject> {
    let merged = JsObject::with_object_proto(context.intrinsics());
    copy_own_properties(base, &merged, context)?;
    copy_own_properties(patch, &merged, context)?;
    Ok(merged)
}

fn property_key_is(key: &PropertyKey, name: &str) -> bool {
    matches!(
        key,
        PropertyKey::String(string) if string.to_std_string_escaped() == name
    )
}

fn merge_button_patch(
    source: &JsObject,
    patch_value: JsValue,
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(patch_button) = patch_value.as_object() else {
        return Ok(patch_value);
    };
    let Some(base_button) = source.get(js_string!("button"), context)?.as_object() else {
        return Ok(patch_value);
    };

    let merged = JsObject::with_object_proto(context.intrinsics());
    copy_own_properties(&base_button, &merged, context)?;
    for key in patch_button.own_property_keys(context)? {
        let mut value = patch_button.get(key.clone(), context)?;
        if property_key_is(&key, "behavior")
            && let Some(patch_behavior) = value.as_object()
            && let Some(base_behavior) = base_button
                .get(js_string!("behavior"), context)?
                .as_object()
        {
            value = merge_object_properties(&base_behavior, &patch_behavior, context)?.into();
        }
        merged.create_data_property_or_throw(key, value, context)?;
    }
    Ok(merged.into())
}

fn registration_update_candidate(
    source: &JsObject,
    patch: &JsObject,
    kind: RegistrationKind,
    context: &mut Context,
) -> JsResult<JsObject> {
    let candidate = JsObject::with_object_proto(context.intrinsics());
    copy_own_properties(source, &candidate, context)?;
    if kind == RegistrationKind::ComposerPill
        && !patch.has_own_property(js_string!("button"), context)?
    {
        // The SDK's `update(patch: Partial<PluginButton>)`.
        let button = merge_button_patch(source, patch.clone().into(), context)?;
        candidate.create_data_property_or_throw(js_string!("button"), button, context)?;
        return Ok(candidate);
    }
    for key in patch.own_property_keys(context)? {
        let mut value = patch.get(key.clone(), context)?;
        if kind == RegistrationKind::ComposerPill && property_key_is(&key, "button") {
            value = merge_button_patch(source, value, context)?;
        }
        candidate.create_data_property_or_throw(key, value, context)?;
    }
    Ok(candidate)
}

fn registration_update(
    _this: &JsValue,
    args: &[JsValue],
    (id,): &(u64,),
    context: &mut Context,
) -> JsResult<JsValue> {
    let patch = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let Some(patch) = patch.as_object() else {
        return Err(type_error("registration update expects an object"));
    };
    let state = HostStateHandle::get(context)?;
    let (kind, source) = {
        let state = state.0.borrow();
        let Some(registration) = state.registrations.get(id) else {
            return Ok(JsValue::undefined());
        };
        (registration.kind, registration.source.clone())
    };
    let candidate = registration_update_candidate(&source, &patch, kind, context)?;
    match kind {
        RegistrationKind::AttachmentSource => {
            return Err(type_error("attachment sources do not support updates"));
        }
        RegistrationKind::Screen
        | RegistrationKind::SidebarHeaderItem
        | RegistrationKind::SidebarFooterItem
        | RegistrationKind::SidebarFooterIcon
        | RegistrationKind::SidebarView
        | RegistrationKind::LegacySidebarItem
        | RegistrationKind::WorkspaceRowBadgeItem
        | RegistrationKind::ComposerPillItem
        | RegistrationKind::ComposerItem
        | RegistrationKind::NewWorkspaceItem
        | RegistrationKind::ChatFooterItem
        | RegistrationKind::Action
        | RegistrationKind::Keybinding
        | RegistrationKind::SlashCommand
        | RegistrationKind::TimelineTransformer
        | RegistrationKind::Theme
        | RegistrationKind::NotificationOpenHandler
        | RegistrationKind::FilePanel => {
            return Err(type_error("surface registrations only support removal"));
        }
        RegistrationKind::SettingsScreen => {
            return Err(type_error("settings screens only support removal"));
        }
        RegistrationKind::TimelineRenderer => {
            return Err(type_error("timeline renderers only support removal"));
        }
        RegistrationKind::WorkspacePanel => {
            let (existing, panel_context) = state
                .0
                .borrow()
                .workspace_panels
                .values()
                .find(|panel| panel.registration_id == *id)
                .map(|panel| (panel.metadata.id.clone(), panel.metadata.context.clone()))
                .ok_or_else(|| type_error("workspace panel registration is no longer active"))?;
            let Some((metadata, component)) = validate_panel(&candidate, panel_context, context)?
            else {
                return Ok(JsValue::undefined());
            };
            if metadata.id != existing {
                return Err(type_error(
                    "registration update cannot change contribution id",
                ));
            }
            if let Some(panel) = state.0.borrow_mut().workspace_panels.get_mut(&existing) {
                panel.metadata = metadata;
                panel.component = component;
            }
        }
        RegistrationKind::CommandCenterItem => {
            let Some((metadata, on_select)) = validate_command_center_item(&candidate, context)?
            else {
                return Ok(JsValue::undefined());
            };
            let mut state = state.0.borrow_mut();
            let existing = state
                .command_center_items
                .values()
                .find(|item| item.registration_id == *id)
                .map(|item| item.metadata.id.clone())
                .ok_or_else(|| type_error("command-center registration is no longer active"))?;
            if metadata.id != existing {
                return Err(type_error(
                    "registration update cannot change contribution id",
                ));
            }
            if let Some(item) = state.command_center_items.get_mut(&existing) {
                item.metadata = metadata;
                item.on_select = on_select;
            }
        }
        RegistrationKind::Generic => {
            let mut state = state.0.borrow_mut();
            if let Some(registration) = state.registrations.get_mut(id) {
                registration.source = candidate;
            }
            state.publish_contributions();
            return Ok(JsValue::undefined());
        }
        RegistrationKind::ComposerPill => {
            let (runtime_generation, header) = {
                let state = state.0.borrow();
                let mut pills = state.composer_pills.values();
                let pill = pills.find(|pill| pill.registration_id == *id);
                let header = pill.is_some_and(|pill| pill.metadata.agent().is_none());
                (state.runtime_generation, header)
            };
            let Some(mut pill) =
                validate_button(&candidate, header, *id, runtime_generation, context)?
            else {
                return Ok(JsValue::undefined());
            };
            // Reading the patch can run plugin getters, so do it before borrowing the state.
            let new_behavior = !patch.get(js_string!("behavior"), context)?.is_undefined();
            let mut state = state.0.borrow_mut();
            let existing = state
                .composer_pills
                .values()
                .find(|pill| pill.registration_id == *id)
                .map(|pill| pill.metadata.key.clone())
                .ok_or_else(|| type_error("composer pill registration is no longer active"))?;
            if pill.metadata.id != state.composer_pills[&existing].metadata.id
                || pill.metadata.workspace_id
                    != state.composer_pills[&existing].metadata.workspace_id
                || pill.metadata.agent_id != state.composer_pills[&existing].metadata.agent_id
            {
                return Err(type_error(
                    "composer pill update cannot change id, workspaceId, or agentId",
                ));
            }
            if let Some(existing_pill) = state.composer_pills.get_mut(&existing) {
                // Upstream keeps an open popover only while it shows the same Content.
                let same_content = match (&existing_pill.behavior, &pill.behavior) {
                    (PillBehavior::Action(_), PillBehavior::Action(_)) => true,
                    (PillBehavior::Popover(old), PillBehavior::Popover(new)) => {
                        JsObject::equals(old, new)
                    }
                    (PillBehavior::Menu(_), PillBehavior::Menu(_)) => !new_behavior,
                    _ => false,
                };
                let same_icon = match (&existing_pill.icon, &pill.icon) {
                    (Some(old), Some(new)) => JsObject::equals(old, new),
                    (old, new) => old.is_none() && new.is_none(),
                };
                let old = existing_pill.behavior.icons();
                let same_menu = !new_behavior || {
                    let new = pill.behavior.icons();
                    old.len() == new.len()
                        && old
                            .iter()
                            .zip(new)
                            .all(|(old, new)| JsObject::equals(old, new))
                };
                pill.metadata.icon_revision =
                    existing_pill.metadata.icon_revision + u64::from(!same_icon || !same_menu);
                pill.metadata.order = existing_pill.metadata.order;
                pill.metadata.pending = existing_pill.metadata.pending;
                let close = pill.metadata.hidden || pill.metadata.disabled || !same_content;
                *existing_pill = pill;
                if close {
                    emit_event(
                        &state.shared,
                        PluginUiEvent::ComposerPopover {
                            surface: ComposerSurface::PillPopover {
                                key: existing.clone(),
                                path: Vec::new(),
                            },
                            workspace_id: state.composer_pills[&existing]
                                .metadata
                                .workspace_id
                                .clone(),
                            agent_id: state.composer_pills[&existing].metadata.agent_id.clone(),
                            open: false,
                        },
                    );
                }
            }
            if let Some(registration) = state.registrations.get_mut(id) {
                registration.source = candidate;
            }
            state.publish_composer_pills();
            return Ok(JsValue::undefined());
        }
    }
    {
        let mut state = state.0.borrow_mut();
        if let Some(registration) = state.registrations.get_mut(id) {
            registration.source = candidate;
        }
        state.publish_contributions();
    }
    Ok(JsValue::undefined())
}

fn client_open_panel(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    open_panel(args, PanelAction::Client, context)
}

/// `openPanel` of a command that ran in `workspace` and, for an agent command, on `agent`.
pub(crate) fn command_open_panel(
    _this: &JsValue,
    args: &[JsValue],
    (workspace, agent): &(Option<String>, Option<String>),
    context: &mut Context,
) -> JsResult<JsValue> {
    let command = PanelAction::Command(workspace.clone(), agent.clone());
    open_panel(args, command, context)
}

enum PanelAction {
    Client,
    Command(Option<String>, Option<String>),
}

fn open_panel(args: &[JsValue], action: PanelAction, context: &mut Context) -> JsResult<JsValue> {
    let panel_id = args
        .first()
        .and_then(|value| value.as_string())
        .map(|value| value.to_std_string_escaped())
        .ok_or_else(|| type_error("openPanel requires a panel id string"))?;
    let mut option = |name: &str| -> JsResult<Option<String>> {
        let Some(options) = args.get(1).and_then(|value| value.as_object()) else {
            return Ok(None);
        };
        Ok(options
            .get(js_string!(name), context)?
            .as_string()
            .map(|value| value.to_std_string_escaped().trim().to_owned())
            .filter(|value| !value.is_empty()))
    };
    let (workspace_id, agent_id) = match action {
        PanelAction::Client => {
            let Some(workspace_id) = option("workspaceId")? else {
                eprintln!(
                    "Ignoring openPanel for {panel_id:?}: Plugin panel context is unavailable"
                );
                return Ok(JsValue::undefined());
            };
            (Some(workspace_id), option("agentId")?)
        }
        // Commands open panels where they ran, and only accept a location.
        PanelAction::Command(workspace_id, agent_id) => (workspace_id, agent_id),
    };
    let requested = match args.get(1).and_then(|value| value.as_object()) {
        Some(options) => options.get(js_string!("location"), context)?,
        None => JsValue::undefined(),
    };
    let location = if requested.is_null_or_undefined() {
        None
    } else {
        Some(requested.to_string(context)?.to_std_string_escaped())
    };
    let state = HostStateHandle::get(context)?;
    let shared = {
        let state = state.0.borrow();
        let Some(panel) = state.workspace_panels.get(&panel_id) else {
            eprintln!("Ignoring openPanel for unknown workspace panel {panel_id:?}");
            return Ok(JsValue::undefined());
        };
        if let Some(location) = &location
            && (!requested.is_string() || !panel.metadata.locations.contains(location))
        {
            return Err(JsNativeError::error()
                .with_message(format!(
                    "Workspace panel {panel_id} does not support {location} location"
                ))
                .into());
        }
        state.shared.clone()
    };
    emit_event(
        &shared,
        PluginUiEvent::OpenPanelRequested {
            agent_id,
            location,
            panel_id,
            workspace_id,
        },
    );
    Ok(JsValue::undefined())
}

// ---- useWorkspace/useRpc/useMutation/react hooks subset ------------------

fn next_hook(context: &mut Context) -> JsResult<(u64, String, usize)> {
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    let Some(rendering) = state.rendering.as_mut() else {
        return Err(type_error(
            "hooks may only be called while rendering a plugin component",
        ));
    };
    let index = rendering.hook_cursor;
    rendering.hook_cursor += 1;
    let scope = rendering.scope.clone();
    let used = rendering.used_hooks.entry(scope.clone()).or_insert(0);
    if *used < index + 1 {
        *used = index + 1;
    }
    Ok((rendering.instance_id, scope, index))
}

fn hook_scope(instance_id: u64, scope: &str) -> (u64, String) {
    (instance_id, scope.to_owned())
}

fn deps_from_value(value: Option<&JsValue>, context: &mut Context) -> JsResult<Vec<JsValue>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_undefined() || value.is_null() {
        return Ok(Vec::new());
    }
    let Some(array) = value.as_object() else {
        return Err(type_error("hook dependency list must be an array"));
    };
    let length = array
        .get(js_string!("length"), context)?
        .to_length(context)?;
    let mut deps = Vec::new();
    for index in 0..length {
        deps.push(array.get(index, context)?);
    }
    Ok(deps)
}

fn deps_equal(left: &[JsValue], right: &[JsValue]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| left.strict_equals(right))
}

fn set_hook_slot(
    state: &mut PluginClientHostState,
    instance_id: u64,
    scope: &str,
    index: usize,
    slot: HookSlot,
) -> JsResult<()> {
    if !state.instances.contains_key(&instance_id) {
        return Err(type_error("component instance is unavailable"));
    }
    let slots = state
        .hooks
        .entry(hook_scope(instance_id, scope))
        .or_default();
    if slots.len() == index {
        slots.push(slot);
    } else if index < slots.len() {
        slots[index] = slot;
    } else {
        return Err(type_error("hook order changed"));
    }
    Ok(())
}

pub(crate) fn use_state(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let (instance_id, scope, index) = next_hook(context)?;
    let state = HostStateHandle::get(context)?;
    if let Some(HookSlot::State { value, setter }) = state
        .0
        .borrow()
        .hooks
        .get(&hook_scope(instance_id, &scope))
        .and_then(|slots| slots.get(index))
    {
        return Ok(JsArray::from_iter([value.clone(), setter.clone().into()], context).into());
    }
    let initial = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let value = match initial.as_callable() {
        Some(init) => init.call(&JsValue::undefined(), &[], context)?,
        None => initial,
    };
    let setter = NativeFunction::from_copy_closure_with_captures(
        set_state,
        (instance_id, scope.clone(), index as u64),
    )
    .to_js_function(context.realm());
    let slot = HookSlot::State {
        value: value.clone(),
        setter: setter.clone(),
    };
    set_hook_slot(&mut state.0.borrow_mut(), instance_id, &scope, index, slot)?;
    Ok(JsArray::from_iter([value, setter.into()], context).into())
}

fn set_state(
    _this: &JsValue,
    args: &[JsValue],
    (instance_id, scope, index): &(u64, String, u64),
    context: &mut Context,
) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let update = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let next = if let Some(updater) = update.as_callable() {
        let current = {
            let state = state.0.borrow();
            let Some(HookSlot::State { value, .. }) = state
                .hooks
                .get(&hook_scope(*instance_id, scope))
                .and_then(|slots| slots.get(*index as usize))
            else {
                return Ok(JsValue::undefined());
            };
            value.clone()
        };
        updater.call(&JsValue::undefined(), &[current], context)?
    } else {
        update
    };
    let mut state = state.0.borrow_mut();
    if let Some(HookSlot::State { value, .. }) = state
        .hooks
        .get_mut(&hook_scope(*instance_id, scope))
        .and_then(|slots| slots.get_mut(*index as usize))
        && !JsValue::same_value(value, &next)
    {
        *value = next;
        state.dirty_instances.insert(*instance_id);
    }
    Ok(JsValue::undefined())
}

fn use_reducer(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let reducer = args
        .first()
        .and_then(|value| value.as_object())
        .and_then(JsFunction::from_object)
        .ok_or_else(|| type_error("useReducer requires a reducer function"))?;
    let (instance_id, scope, index) = next_hook(context)?;
    let state = HostStateHandle::get(context)?;
    if let Some(HookSlot::Reducer { value, dispatch }) = state
        .0
        .borrow()
        .hooks
        .get(&hook_scope(instance_id, &scope))
        .and_then(|slots| slots.get(index))
    {
        return Ok(JsArray::from_iter([value.clone(), dispatch.clone().into()], context).into());
    }
    let initial_arg = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    let initializer = args.get(2).cloned().unwrap_or_else(JsValue::undefined);
    let value = if let Some(init) = initializer.as_callable() {
        init.call(&JsValue::undefined(), &[initial_arg], context)?
    } else if let Some(init) = initial_arg.as_callable() {
        init.call(&JsValue::undefined(), &[], context)?
    } else {
        initial_arg
    };
    let dispatch = NativeFunction::from_copy_closure_with_captures(
        dispatch_reducer,
        (instance_id, scope.clone(), index as u64, reducer),
    )
    .to_js_function(context.realm());
    let slot = HookSlot::Reducer {
        value: value.clone(),
        dispatch: dispatch.clone(),
    };
    set_hook_slot(&mut state.0.borrow_mut(), instance_id, &scope, index, slot)?;
    Ok(JsArray::from_iter([value, dispatch.into()], context).into())
}

fn dispatch_reducer(
    _this: &JsValue,
    args: &[JsValue],
    (instance_id, scope, index, reducer): &(u64, String, u64, JsFunction),
    context: &mut Context,
) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let action = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let current = {
        let state = state.0.borrow();
        let Some(HookSlot::Reducer { value, .. }) = state
            .hooks
            .get(&hook_scope(*instance_id, scope))
            .and_then(|slots| slots.get(*index as usize))
        else {
            return Ok(JsValue::undefined());
        };
        value.clone()
    };
    let next = reducer.call(&JsValue::undefined(), &[current, action], context)?;
    let mut state = state.0.borrow_mut();
    if let Some(HookSlot::Reducer { value, .. }) = state
        .hooks
        .get_mut(&hook_scope(*instance_id, scope))
        .and_then(|slots| slots.get_mut(*index as usize))
        && !JsValue::same_value(value, &next)
    {
        *value = next;
        state.dirty_instances.insert(*instance_id);
    }
    Ok(JsValue::undefined())
}

pub(crate) fn use_ref(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let (instance_id, scope, index) = next_hook(context)?;
    let state = HostStateHandle::get(context)?;
    if let Some(HookSlot::Ref { value }) = state
        .0
        .borrow()
        .hooks
        .get(&hook_scope(instance_id, &scope))
        .and_then(|slots| slots.get(index))
    {
        return Ok(value.clone().into());
    }
    let initial = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let object = ObjectInitializer::new(context)
        .property(js_string!("current"), initial, Attribute::all())
        .build();
    set_hook_slot(
        &mut state.0.borrow_mut(),
        instance_id,
        &scope,
        index,
        HookSlot::Ref {
            value: object.clone(),
        },
    )?;
    Ok(object.into())
}

pub(crate) fn use_effect(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    register_effect(args, false, context)?;
    Ok(JsValue::undefined())
}

pub(crate) fn use_layout_effect(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    register_effect(args, true, context)?;
    Ok(JsValue::undefined())
}

fn register_effect(args: &[JsValue], layout: bool, context: &mut Context) -> JsResult<()> {
    let create = args
        .first()
        .and_then(|value| value.as_object())
        .and_then(JsFunction::from_object)
        .ok_or_else(|| type_error("useEffect requires a function"))?;
    let deps = deps_from_value(args.get(1), context)?;
    let (instance_id, scope, index) = next_hook(context)?;
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    let existing = state
        .hooks
        .get(&hook_scope(instance_id, &scope))
        .and_then(|slots| slots.get(index))
        .cloned();
    let changed = match &existing {
        Some(HookSlot::Effect {
            deps: old, pending, ..
        }) => !*pending && !deps_equal(old, &deps),
        _ => true,
    };
    let cleanup = match existing {
        Some(HookSlot::Effect { cleanup, .. }) => cleanup,
        _ => None,
    };
    if !changed {
        return Ok(());
    }
    let slot = HookSlot::Effect {
        deps,
        create,
        cleanup,
        layout,
        pending: true,
    };
    set_hook_slot(&mut state, instance_id, &scope, index, slot)?;
    Ok(())
}

fn use_memo(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let factory = args
        .first()
        .and_then(|value| value.as_object())
        .and_then(JsFunction::from_object)
        .ok_or_else(|| type_error("useMemo requires a factory function"))?;
    let deps = deps_from_value(args.get(1), context)?;
    let (instance_id, scope, index) = next_hook(context)?;
    let state = HostStateHandle::get(context)?;
    let key = hook_scope(instance_id, &scope);
    let cached = {
        let state = state.0.borrow();
        match state.hooks.get(&key).and_then(|slots| slots.get(index)) {
            Some(HookSlot::Memo { value, deps: old }) if deps_equal(old, &deps) => {
                Some(value.clone())
            }
            _ => None,
        }
    };
    if let Some(cached) = cached {
        return Ok(cached);
    }
    let value = factory.call(&JsValue::undefined(), &[], context)?;
    set_hook_slot(
        &mut state.0.borrow_mut(),
        instance_id,
        &scope,
        index,
        HookSlot::Memo {
            value: value.clone(),
            deps,
        },
    )?;
    Ok(value)
}

fn use_callback(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let callback = args.first().cloned().unwrap_or_else(JsValue::undefined);
    if callback
        .as_object()
        .and_then(JsFunction::from_object)
        .is_none()
    {
        return Err(type_error("useCallback requires a function"));
    }
    let deps = deps_from_value(args.get(1), context)?;
    let (instance_id, scope, index) = next_hook(context)?;
    let state = HostStateHandle::get(context)?;
    let key = hook_scope(instance_id, &scope);
    let cached = {
        let state = state.0.borrow();
        match state.hooks.get(&key).and_then(|slots| slots.get(index)) {
            Some(HookSlot::Callback { value, deps: old }) if deps_equal(old, &deps) => {
                Some(value.clone())
            }
            _ => None,
        }
    };
    if let Some(cached) = cached {
        return Ok(cached);
    }
    set_hook_slot(
        &mut state.0.borrow_mut(),
        instance_id,
        &scope,
        index,
        HookSlot::Callback {
            value: callback.clone(),
            deps,
        },
    )?;
    Ok(callback)
}

fn use_workspace(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let hook = next_hook(context)?;
    let input = render_input(context)
        .ok_or_else(|| type_error("useWorkspace requires an active render"))?;
    let given = args.first().filter(|id| !id.is_null_or_undefined());
    let requested = entity_id(given, context)?;
    if given.is_some() && requested.is_none() {
        return Err(type_error("useWorkspace requires a workspace ref or id"));
    }
    let shown = JsValue::from(JsString::from(input.workspace_id.as_str()));
    let target = given.unwrap_or(&shown);
    let mut workspace = find_entity("workspaces", Some(target), context)?;
    let found = workspace.clone();
    // The panel can be drawn before the host published its directory.
    if workspace.is_null()
        && !input.workspace_id.is_empty()
        && requested.is_none_or(|id| id == input.workspace_id)
    {
        let mut known = ObjectInitializer::new(context);
        for (name, value) in [("id", &input.workspace_id), ("name", &input.workspace_name)] {
            let value = JsString::from(value.as_str());
            known.property(JsString::from(name), value, Attribute::all());
        }
        workspace = known.build().into();
    }
    let found = ("workspaces", target, found);
    select_entity(hook, found, workspace, args, context)
}

fn create_context(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let default_value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let state = HostStateHandle::get(context)?;
    let id = {
        let mut state = state.0.borrow_mut();
        let id = state.next_context_id;
        state.next_context_id += 1;
        id
    };
    let provider = ObjectInitializer::new(context)
        .property(
            js_string!("$$typeof"),
            js_string!("paseo.context.provider"),
            Attribute::all(),
        )
        .property(
            js_string!("_contextId"),
            JsValue::from(id as f64),
            Attribute::all(),
        )
        .build();
    let context_object = ObjectInitializer::new(context)
        .property(
            js_string!("_contextId"),
            JsValue::from(id as f64),
            Attribute::all(),
        )
        .property(js_string!("_currentValue"), default_value, Attribute::all())
        .property(js_string!("Provider"), provider.clone(), Attribute::all())
        .property(js_string!("Consumer"), provider, Attribute::all())
        .build();
    Ok(context_object.into())
}

fn use_context(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(context_object) = args.first().and_then(JsValue::as_object) else {
        return Err(type_error("useContext expects a context object"));
    };
    let id = context_object
        .get(js_string!("_contextId"), context)?
        .as_number()
        .map(|value| value as u64)
        .ok_or_else(|| type_error("useContext expects a context created by createContext"))?;
    let state = HostStateHandle::get(context)?;
    let state = state.0.borrow();
    if let Some(rendering) = &state.rendering {
        for (stack_id, value) in rendering.context_stack.iter().rev() {
            if *stack_id == id {
                return Ok(value.clone());
            }
        }
    }
    context_object.get(js_string!("_currentValue"), context)
}

pub(crate) fn push_component_scope(
    scope: String,
    context: &mut Context,
) -> JsResult<(String, usize)> {
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    let Some(rendering) = state.rendering.as_mut() else {
        return Err(type_error("component rendering is unavailable"));
    };
    let previous_scope = std::mem::replace(&mut rendering.scope, scope);
    let previous_cursor = std::mem::replace(&mut rendering.hook_cursor, 0);
    Ok((previous_scope, previous_cursor))
}

pub(crate) fn pop_component_scope(previous: (String, usize), context: &mut Context) {
    if let Ok(state) = HostStateHandle::get(context) {
        let mut state = state.0.borrow_mut();
        if let Some(rendering) = state.rendering.as_mut() {
            rendering.scope = previous.0;
            rendering.hook_cursor = previous.1;
        }
    }
}

pub(crate) fn push_context_value(
    context_id: u64,
    value: JsValue,
    context: &mut Context,
) -> JsResult<()> {
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    let Some(rendering) = state.rendering.as_mut() else {
        return Err(type_error(
            "context provider rendered outside a component render",
        ));
    };
    rendering.context_stack.push((context_id, value));
    Ok(())
}

pub(crate) fn pop_context_value(context: &mut Context) {
    if let Ok(state) = HostStateHandle::get(context) {
        let mut state = state.0.borrow_mut();
        if let Some(rendering) = state.rendering.as_mut() {
            rendering.context_stack.pop();
        }
    }
}

pub(crate) fn render_input(context: &mut Context) -> Option<PanelRenderInput> {
    HostStateHandle::get(context)
        .ok()
        .and_then(|state| state.0.borrow().rendering.as_ref().map(|r| r.input.clone()))
}

fn shallow_equal(left: &JsValue, right: &JsValue, context: &mut Context) -> JsResult<bool> {
    let comparator = {
        let state = HostStateHandle::get(context)?;
        let state = state.0.borrow();
        state.shallow_equal.clone()
    };
    Ok(comparator
        .call(
            &JsValue::undefined(),
            &[left.clone(), right.clone()],
            context,
        )?
        .to_boolean())
}

fn use_rpc(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let contract = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let Some(contract) = contract.as_object() else {
        return Err(type_error("useRpc expects an RPC contract object"));
    };
    let deps = vec![contract.clone().into()];
    let (instance_id, scope, index) = next_hook(context)?;
    let state = HostStateHandle::get(context)?;
    let key = hook_scope(instance_id, &scope);
    let cached = {
        let state = state.0.borrow();
        match state.hooks.get(&key).and_then(|slots| slots.get(index)) {
            Some(HookSlot::Memo {
                value,
                deps: old_deps,
            }) if deps_equal(old_deps, &deps) => Some(value.clone()),
            _ => None,
        }
    };
    if let Some(cached) = cached {
        return Ok(cached);
    }
    let function = NativeFunction::from_copy_closure_with_captures(call_rpc_contract, (contract,))
        .to_js_function(context.realm());
    let value: JsValue = function.into();
    set_hook_slot(
        &mut state.0.borrow_mut(),
        instance_id,
        &scope,
        index,
        HookSlot::Memo {
            value: value.clone(),
            deps,
        },
    )?;
    Ok(value)
}

/// `client.rpc(contract, input)`, the call `useRpc` returns to components.
pub(crate) fn client_rpc(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let contract = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("client.rpc expects an RPC contract object"))?;
    call_rpc_contract(this, &args[1..], &(contract,), context)
}

fn call_rpc_contract(
    _this: &JsValue,
    args: &[JsValue],
    (contract,): &(JsObject,),
    context: &mut Context,
) -> JsResult<JsValue> {
    let name = contract
        .get(js_string!("name"), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .ok_or_else(|| type_error("RPC contract requires a string name"))?;
    let input_schema = schema_shape_from_value(&contract.get(js_string!("input"), context)?)
        .map_err(type_error)?;
    let output_schema = schema_shape_from_value(&contract.get(js_string!("output"), context)?)
        .map_err(type_error)?;
    let input = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let input_json = input
        .to_json(context)
        .map_err(|error| type_error(format!("RPC input is not JSON-compatible: {error}")))?;
    let input_json = input_schema
        .validate_input(input_json.as_ref())
        .map_err(type_error)?;
    let (promise, resolvers) = JsPromise::new_pending(context);
    let state = HostStateHandle::get(context)?;
    let (operation_id, host, commands) = {
        let mut state = state.0.borrow_mut();
        if !state.active {
            return Err(type_error("plugin client runtime is no longer active"));
        }
        let operation_id = state.allocate_operation_id();
        state.pending_operations.insert(
            operation_id,
            PendingOperation::Rpc {
                resolvers,
                output: output_schema,
                method: name.clone(),
            },
        );
        (operation_id, state.host.clone(), state.commands.clone())
    };
    let completion_commands = commands.clone();
    let completion = HostCompletion::new(move |result| {
        let _ = completion_commands.send(WorkerCommand::RpcCompleted {
            operation_id,
            result,
        });
    });
    host.invoke_rpc_output(
        RpcInvocation {
            operation_id,
            method: name,
            input: input_json,
        },
        completion,
    );
    Ok(promise.into())
}

pub(crate) fn optional_function(
    object: &JsObject,
    name: &str,
    context: &mut Context,
) -> JsResult<Option<JsFunction>> {
    let value = object.get(JsString::from(name), context)?;
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    let Some(object) = value.as_object() else {
        return Err(type_error(format!("{name} must be a function")));
    };
    JsFunction::from_object(object)
        .map(Some)
        .ok_or_else(|| type_error(format!("{name} must be a function")))
}

fn use_mutation(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let options = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let Some(options) = options.as_object() else {
        return Err(type_error("useMutation expects an options object"));
    };
    let mutation_fn = extract_function(&options, "mutationFn", context)?;
    let on_mutate = optional_function(&options, "onMutate", context)?;
    let on_success = optional_function(&options, "onSuccess", context)?;
    let on_error = optional_function(&options, "onError", context)?;
    let on_settled = optional_function(&options, "onSettled", context)?;
    let (instance_id, scope, index) = next_hook(context)?;
    let state = HostStateHandle::get(context)?;
    let key = hook_scope(instance_id, &scope);
    let existing = state
        .0
        .borrow()
        .hooks
        .get(&key)
        .and_then(|slots| slots.get(index))
        .cloned();
    if !matches!(existing, Some(HookSlot::Mutation(_))) {
        let mutate = NativeFunction::from_copy_closure_with_captures(
            mutation_mutate,
            (instance_id, scope.clone(), index as u64, false),
        )
        .to_js_function(context.realm());
        let mutate_async = NativeFunction::from_copy_closure_with_captures(
            mutation_mutate,
            (instance_id, scope.clone(), index as u64, true),
        )
        .to_js_function(context.realm());
        let reset = NativeFunction::from_copy_closure_with_captures(
            mutation_reset,
            (instance_id, scope.clone(), index as u64),
        )
        .to_js_function(context.realm());
        let slot = HookSlot::Mutation(MutationSlot {
            data: JsValue::undefined(),
            error: JsValue::null(),
            variables: JsValue::undefined(),
            context: JsValue::undefined(),
            has_data: false,
            has_error: false,
            is_pending: false,
            generation: 0,
            mutation_fn: mutation_fn.clone(),
            on_mutate: on_mutate.clone(),
            on_success: on_success.clone(),
            on_error: on_error.clone(),
            on_settled: on_settled.clone(),
            call_on_success: None,
            call_on_error: None,
            call_on_settled: None,
            resolve: None,
            reject: None,
            mutate,
            mutate_async,
            reset,
        });
        set_hook_slot(&mut state.0.borrow_mut(), instance_id, &scope, index, slot)?;
    } else {
        let mut state = state.0.borrow_mut();
        if let Some(HookSlot::Mutation(slot)) = state
            .hooks
            .get_mut(&key)
            .and_then(|slots| slots.get_mut(index))
        {
            slot.mutation_fn = mutation_fn;
            slot.on_mutate = on_mutate;
            slot.on_success = on_success;
            slot.on_error = on_error;
            slot.on_settled = on_settled;
        }
    }

    let getters = [
        ("data", 0u8),
        ("error", 1u8),
        ("variables", 2u8),
        ("isPending", 3u8),
        ("isError", 4u8),
        ("isSuccess", 5u8),
        ("isIdle", 6u8),
        ("status", 7u8),
    ]
    .map(|(name, field)| {
        (
            name,
            NativeFunction::from_copy_closure_with_captures(
                mutation_getter,
                (instance_id, scope.clone(), index as u64, field),
            )
            .to_js_function(context.realm()),
        )
    });
    let (mutate, mutate_async, reset) = {
        let state = state.0.borrow();
        let Some(HookSlot::Mutation(slot)) =
            state.hooks.get(&key).and_then(|slots| slots.get(index))
        else {
            return Err(type_error("mutation hook order changed"));
        };
        (
            slot.mutate.clone(),
            slot.mutate_async.clone(),
            slot.reset.clone(),
        )
    };
    let mut result = ObjectInitializer::new(context);
    for (name, getter) in getters {
        result.accessor(
            JsString::from(name),
            Some(getter),
            None,
            Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
        );
    }
    result.property(js_string!("mutate"), mutate, Attribute::all());
    result.property(js_string!("mutateAsync"), mutate_async, Attribute::all());
    result.property(js_string!("reset"), reset, Attribute::all());
    Ok(result.build().into())
}

fn mutation_getter(
    _this: &JsValue,
    _args: &[JsValue],
    (instance_id, scope, index, field): &(u64, String, u64, u8),
    context: &mut Context,
) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let state = state.0.borrow();
    let Some(HookSlot::Mutation(slot)) = state
        .hooks
        .get(&hook_scope(*instance_id, scope))
        .and_then(|slots| slots.get(*index as usize))
    else {
        return Ok(JsValue::undefined());
    };
    Ok(match field {
        0 => slot.data.clone(),
        1 => slot.error.clone(),
        2 => slot.variables.clone(),
        3 => slot.is_pending.into(),
        4 => slot.has_error.into(),
        5 => slot.has_data.into(),
        6 => (!slot.is_pending && !slot.has_data && !slot.has_error).into(),
        _ => JsString::from(if slot.is_pending {
            "pending"
        } else if slot.has_error {
            "error"
        } else if slot.has_data {
            "success"
        } else {
            "idle"
        })
        .into(),
    })
}

fn mutation_mutate(
    _this: &JsValue,
    args: &[JsValue],
    (instance_id, scope, index, as_promise): &(u64, String, u64, bool),
    context: &mut Context,
) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let input = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let call_options = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    let call_on_success = call_options
        .as_object()
        .map(|object| optional_function(&object, "onSuccess", context))
        .transpose()?
        .flatten();
    let call_on_error = call_options
        .as_object()
        .map(|object| optional_function(&object, "onError", context))
        .transpose()?
        .flatten();
    let call_on_settled = call_options
        .as_object()
        .map(|object| optional_function(&object, "onSettled", context))
        .transpose()?
        .flatten();
    let (promise, resolve, reject) = if *as_promise {
        let (promise, resolvers) = JsPromise::new_pending(context);
        (
            Some(promise),
            Some(resolvers.resolve),
            Some(resolvers.reject),
        )
    } else {
        (None, None, None)
    };
    let (mutation_fn, on_mutate, generation) = {
        let mut state = state.0.borrow_mut();
        let mutation = {
            let Some(HookSlot::Mutation(slot)) = state
                .hooks
                .get_mut(&hook_scope(*instance_id, scope))
                .and_then(|slots| slots.get_mut(*index as usize))
            else {
                return Err(type_error("mutation hook is unavailable"));
            };
            slot.generation += 1;
            slot.is_pending = true;
            slot.has_error = false;
            slot.error = JsValue::null();
            slot.variables = input.clone();
            slot.context = JsValue::undefined();
            slot.call_on_success = call_on_success;
            slot.call_on_error = call_on_error;
            slot.call_on_settled = call_on_settled;
            slot.resolve = resolve;
            slot.reject = reject;
            (
                slot.mutation_fn.clone(),
                slot.on_mutate.clone(),
                slot.generation,
            )
        };
        state.dirty_instances.insert(*instance_id);
        mutation
    };
    let context_value = if let Some(on_mutate) = on_mutate {
        match on_mutate.call(&JsValue::undefined(), std::slice::from_ref(&input), context) {
            Ok(value) => value,
            Err(error) => {
                let opaque = error.into_opaque(context)?;
                mutation_rejected(
                    &JsValue::undefined(),
                    &[opaque],
                    &(*instance_id, scope.clone(), *index, generation),
                    context,
                )?;
                return Ok(promise.map_or(JsValue::undefined(), JsValue::from));
            }
        }
    } else {
        JsValue::undefined()
    };
    {
        let mut state = state.0.borrow_mut();
        if let Some(HookSlot::Mutation(slot)) = state
            .hooks
            .get_mut(&hook_scope(*instance_id, scope))
            .and_then(|slots| slots.get_mut(*index as usize))
            && slot.generation == generation
        {
            slot.context = context_value.clone();
        }
    }
    let result =
        match mutation_fn.call(&JsValue::undefined(), std::slice::from_ref(&input), context) {
            Ok(result) => result,
            Err(error) => {
                let opaque = error.into_opaque(context)?;
                mutation_rejected(
                    &JsValue::undefined(),
                    &[opaque],
                    &(*instance_id, scope.clone(), *index, generation),
                    context,
                )?;
                return Ok(promise.map_or(JsValue::undefined(), JsValue::from));
            }
        };
    let Some(object) = result.as_object() else {
        mutation_resolved(
            &JsValue::undefined(),
            &[result],
            &(*instance_id, scope.clone(), *index, generation),
            context,
        )?;
        return Ok(promise.map_or(JsValue::undefined(), JsValue::from));
    };
    let Ok(js_promise) = JsPromise::from_object(object) else {
        mutation_resolved(
            &JsValue::undefined(),
            &[result],
            &(*instance_id, scope.clone(), *index, generation),
            context,
        )?;
        return Ok(promise.map_or(JsValue::undefined(), JsValue::from));
    };
    let resolved = NativeFunction::from_copy_closure_with_captures(
        mutation_resolved,
        (*instance_id, scope.clone(), *index, generation),
    )
    .to_js_function(context.realm());
    let rejected = NativeFunction::from_copy_closure_with_captures(
        mutation_rejected,
        (*instance_id, scope.clone(), *index, generation),
    )
    .to_js_function(context.realm());
    js_promise.then(Some(resolved), Some(rejected), context)?;
    Ok(promise.map_or(JsValue::undefined(), JsValue::from))
}

fn mutation_reset(
    _this: &JsValue,
    _args: &[JsValue],
    (instance_id, scope, index): &(u64, String, u64),
    context: &mut Context,
) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    if let Some(HookSlot::Mutation(slot)) = state
        .hooks
        .get_mut(&hook_scope(*instance_id, scope))
        .and_then(|slots| slots.get_mut(*index as usize))
    {
        slot.generation += 1;
        slot.data = JsValue::undefined();
        slot.error = JsValue::null();
        slot.variables = JsValue::undefined();
        slot.context = JsValue::undefined();
        slot.has_data = false;
        slot.has_error = false;
        slot.is_pending = false;
        slot.call_on_success = None;
        slot.call_on_error = None;
        slot.call_on_settled = None;
        slot.resolve = None;
        slot.reject = None;
        state.dirty_instances.insert(*instance_id);
    }
    Ok(JsValue::undefined())
}

fn mutation_resolved(
    _this: &JsValue,
    args: &[JsValue],
    (instance_id, scope, index, generation): &(u64, String, u64, u64),
    context: &mut Context,
) -> JsResult<JsValue> {
    let value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let state = HostStateHandle::get(context)?;
    let (updated, details) = {
        let mut state = state.0.borrow_mut();
        let mut result = None;
        if let Some(HookSlot::Mutation(slot)) = state
            .hooks
            .get_mut(&hook_scope(*instance_id, scope))
            .and_then(|slots| slots.get_mut(*index as usize))
            && slot.generation == *generation
        {
            slot.data = value.clone();
            slot.error = JsValue::null();
            slot.has_data = true;
            slot.has_error = false;
            slot.is_pending = false;
            result = Some((
                slot.variables.clone(),
                slot.context.clone(),
                slot.on_success.clone(),
                slot.call_on_success.take(),
                slot.on_settled.clone(),
                slot.call_on_settled.take(),
                slot.resolve.take(),
            ));
        }
        if result.is_some() {
            state.dirty_instances.insert(*instance_id);
        }
        (result.is_some(), result)
    };
    if updated {
        let (
            variables,
            mutation_context,
            on_success,
            call_on_success,
            on_settled,
            call_on_settled,
            resolve,
        ) = details.unwrap();
        for callback in [on_success, call_on_success].into_iter().flatten() {
            let _ = callback.call(
                &JsValue::undefined(),
                &[value.clone(), variables.clone(), mutation_context.clone()],
                context,
            );
        }
        for callback in [on_settled, call_on_settled].into_iter().flatten() {
            let _ = callback.call(
                &JsValue::undefined(),
                &[
                    value.clone(),
                    JsValue::null(),
                    variables.clone(),
                    mutation_context.clone(),
                ],
                context,
            );
        }
        if let Some(resolve) = resolve {
            let _ = resolve.call(&JsValue::undefined(), &[value], context);
        }
    }
    Ok(JsValue::undefined())
}

fn mutation_rejected(
    _this: &JsValue,
    args: &[JsValue],
    (instance_id, scope, index, generation): &(u64, String, u64, u64),
    context: &mut Context,
) -> JsResult<JsValue> {
    let value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let state = HostStateHandle::get(context)?;
    let (updated, details) = {
        let mut state = state.0.borrow_mut();
        let mut details = None;
        if let Some(HookSlot::Mutation(slot)) = state
            .hooks
            .get_mut(&hook_scope(*instance_id, scope))
            .and_then(|slots| slots.get_mut(*index as usize))
            && slot.generation == *generation
        {
            slot.error = value.clone();
            slot.has_error = true;
            slot.is_pending = false;
            details = Some((
                slot.variables.clone(),
                slot.context.clone(),
                slot.on_error.clone(),
                slot.call_on_error.take(),
                slot.on_settled.clone(),
                slot.call_on_settled.take(),
                slot.reject.take(),
            ));
        }
        if details.is_some() {
            state.dirty_instances.insert(*instance_id);
        }
        (details.is_some(), details)
    };
    if updated {
        let (
            variables,
            mutation_context,
            on_error,
            call_on_error,
            on_settled,
            call_on_settled,
            reject,
        ) = details.unwrap();
        for callback in [on_error, call_on_error].into_iter().flatten() {
            let _ = callback.call(
                &JsValue::undefined(),
                &[value.clone(), variables.clone(), mutation_context.clone()],
                context,
            );
        }
        for callback in [on_settled, call_on_settled].into_iter().flatten() {
            let _ = callback.call(
                &JsValue::undefined(),
                &[
                    JsValue::undefined(),
                    value.clone(),
                    variables.clone(),
                    mutation_context.clone(),
                ],
                context,
            );
        }
        if let Some(reject) = reject {
            let _ = reject.call(&JsValue::undefined(), &[value], context);
        }
    }
    Ok(JsValue::undefined())
}

// ---- console --------------------------------------------------------------

pub(crate) fn install_console(context: &mut Context) -> JsResult<()> {
    let console = {
        let mut console = ObjectInitializer::new(context);
        for (name, callback) in [
            ("log", console_log as NativeCallback),
            ("info", console_log as NativeCallback),
            ("debug", console_log as NativeCallback),
            ("warn", console_error as NativeCallback),
            ("error", console_error as NativeCallback),
        ] {
            console.function(
                NativeFunction::from_copy_closure(callback),
                JsString::from(name),
                0,
            );
        }
        console.build()
    };
    context.register_global_property(js_string!("console"), console, Attribute::all())
}

fn console_log(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    emit_console(args, ConsoleStream::Stdout, context)
}

fn console_error(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    emit_console(args, ConsoleStream::Stderr, context)
}

pub(crate) fn emit_console(
    args: &[JsValue],
    stream: ConsoleStream,
    context: &mut Context,
) -> JsResult<JsValue> {
    let mut parts = Vec::with_capacity(args.len());
    for value in args {
        parts.push(value.to_string(context)?.to_std_string_escaped());
    }
    let state = HostStateHandle::get(context)?;
    let shared = state.0.borrow().shared.clone();
    emit_event(
        &shared,
        PluginUiEvent::Console {
            stream,
            message: parts.join(" "),
        },
    );
    Ok(JsValue::undefined())
}

// ---- small utilities ------------------------------------------------------

pub(crate) fn own_string_keys(
    object: &JsObject,
    context: &mut Context,
) -> JsResult<Vec<(PropertyKey, String)>> {
    let mut keys = Vec::new();
    for key in object.own_property_keys(context)? {
        let name = match &key {
            PropertyKey::String(string) => string.to_std_string_escaped(),
            PropertyKey::Index(index) => index.get().to_string(),
            PropertyKey::Symbol(_) => {
                return Err(type_error(
                    "symbol properties are unsupported in plugin host contracts",
                ));
            }
        };
        keys.push((key, name));
    }
    Ok(keys)
}

/// What upstream throws as `new Error`.
pub(crate) fn plugin_error(message: impl Into<String>) -> JsError {
    JsNativeError::error().with_message(message.into()).into()
}

pub(crate) fn type_error(message: impl Into<String>) -> JsError {
    JsNativeError::typ().with_message(message.into()).into()
}

// Subscription hooks retain their last status after the transport closes. Keeping the
// callback in the slot means rerenders can replace it without restarting the stream.
#[derive(Clone)]
pub(crate) struct SubscriptionSlot {
    operation_id: u64,
    contract: JsValue,
    input: JsValue,
    callback: JsFunction,
    status: JsValue,
}

pub(crate) enum SubscriptionObserver {
    Hook(u64, String, usize),
    Client {
        callback: JsFunction,
        closed: Option<JsFunction>,
    },
}

pub(crate) struct SubscriptionOperation {
    pub ready: Option<ResolvingFunctions>,
    observer: SubscriptionObserver,
    schema: PluginSchemaShape,
    abort_signal: Option<u64>,
}

pub(crate) fn cancel_removed_subscriptions(
    previous: &[HookSlot],
    current: &[HookSlot],
    state: &mut PluginClientHostState,
) {
    for (index, slot) in previous.iter().enumerate() {
        if let HookSlot::Subscription(old) = slot
            && !matches!(current.get(index),Some(HookSlot::Subscription(new)) if new.operation_id == old.operation_id)
            && state.pending_operations.remove(&old.operation_id).is_some()
        {
            state.host.cancel_rpc(old.operation_id);
        }
    }
}

fn subscription_status(status: &str, error: Option<JsValue>, context: &mut Context) -> JsValue {
    let mut value = ObjectInitializer::new(context);
    value.property(
        js_string!("status"),
        JsString::from(status),
        Attribute::all(),
    );
    if let Some(error) = error {
        value.property(js_string!("error"), error, Attribute::all());
    }
    value.build().into()
}

fn start_subscription(
    operation_id: u64,
    contract: &JsValue,
    input: &JsValue,
    observer: SubscriptionObserver,
    ready: Option<ResolvingFunctions>,
    abort_signal: Option<u64>,
    context: &mut Context,
) -> JsResult<()> {
    let contract = contract
        .as_object()
        .ok_or_else(|| type_error("subscription contract required"))?;
    let method = required_string(&contract, "name", context)?;
    let schema = schema_shape_from_value(&contract.get(js_string!("event"), context)?)
        .map_err(type_error)?;
    let input_schema = schema_shape_from_value(&contract.get(js_string!("input"), context)?)
        .map_err(type_error)?;
    let input = input.to_json(context)?;
    input_schema
        .validate_input(input.as_ref())
        .map_err(type_error)?;
    let invocation = RpcInvocation {
        operation_id,
        method,
        input,
    };
    open_subscription(
        operation_id,
        schema,
        observer,
        ready,
        abort_signal,
        context,
        |host, events| host.subscribe_rpc(invocation, events),
    )
}

pub(crate) fn open_subscription(
    operation_id: u64,
    schema: PluginSchemaShape,
    observer: SubscriptionObserver,
    ready: Option<ResolvingFunctions>,
    abort_signal: Option<u64>,
    context: &mut Context,
    start: impl FnOnce(&dyn PluginClientHost, RpcEventSink),
) -> JsResult<()> {
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    if !state.active || abort_signal.is_some_and(|id| state.aborted_signals.contains(&id)) {
        drop(state);
        let error = type_error("Subscription released");
        if let Some(ready) = ready {
            ready.reject.call(
                &JsValue::undefined(),
                &[error.into_opaque(context)?],
                context,
            )?;
            return Ok(());
        }
        return Err(error);
    }
    let events = RpcEventSink::new(operation_id, state.commands.clone());
    state.pending_operations.insert(
        operation_id,
        PendingOperation::Subscription(SubscriptionOperation {
            ready,
            observer,
            schema,
            abort_signal,
        }),
    );
    let host = state.host.clone();
    drop(state);
    start(host.as_ref(), events);
    Ok(())
}

fn timeline_agent_id(args: &[JsValue]) -> JsResult<String> {
    args.first()
        .and_then(JsValue::as_string)
        .map(|id| id.to_std_string_escaped())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| type_error("agents.ref requires an agent id"))
}

pub(crate) fn subscribe_timeline(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let agent_id = timeline_agent_id(args)?;
    let function = |index: usize| {
        args.get(index)
            .and_then(JsValue::as_object)
            .and_then(JsFunction::from_object)
    };
    let callback = function(1).ok_or_else(|| type_error("timeline handler required"))?;
    let closed = function(2);
    let connection = crate::client_paseo::connection(args.get(3));
    let operation_id = HostStateHandle::get(context)?
        .0
        .borrow_mut()
        .allocate_operation_id();
    let (promise, ready) = JsPromise::new_pending(context);
    open_subscription(
        operation_id,
        PluginSchemaShape::Unknown,
        SubscriptionObserver::Client { callback, closed },
        Some(ready),
        None,
        context,
        |host, events| host.subscribe_agent_timeline(operation_id, connection, &agent_id, events),
    )?;
    subscription_handle(operation_id, promise, context)
}

pub(crate) fn fetch_timeline(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let agent_id = timeline_agent_id(args)?;
    let options = match args.get(1) {
        Some(options) => options.to_json(context)?.unwrap_or_default(),
        None => serde_json::Value::Null,
    };
    let connection = crate::client_paseo::connection(args.get(2));
    crate::client_paseo::call(
        "agent timeline",
        context,
        |host, operation_id, completion| {
            host.fetch_agent_timeline(operation_id, connection, &agent_id, options, completion);
        },
    )
}

fn use_subscription(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let [contract, input, callback, ..] = args else {
        return Err(type_error(
            "useSubscription requires a contract, input and callback",
        ));
    };
    let callback = callback
        .as_object()
        .and_then(JsFunction::from_object)
        .ok_or_else(|| type_error("subscription callback required"))?;
    let (id, scope, index) = next_hook(context)?;
    let state = HostStateHandle::get(context)?;
    let key = hook_scope(id, &scope);
    let previous = state
        .0
        .borrow()
        .hooks
        .get(&key)
        .and_then(|slots| slots.get(index))
        .cloned();
    let slot = if let Some(HookSlot::Subscription(old)) = previous
        && old.contract.strict_equals(contract)
        && shallow_equal(&old.input, input, context)?
    {
        SubscriptionSlot { callback, ..old }
    } else {
        let operation_id = state.0.borrow_mut().allocate_operation_id();
        let status = match start_subscription(
            operation_id,
            contract,
            input,
            SubscriptionObserver::Hook(id, scope.clone(), index),
            None,
            None,
            context,
        ) {
            Ok(()) => subscription_status("connecting", None, context),
            Err(error) => subscription_status("error", Some(error.into_opaque(context)?), context),
        };
        SubscriptionSlot {
            operation_id,
            contract: contract.clone(),
            input: input.clone(),
            callback,
            status,
        }
    };
    let result = slot.status.clone();
    set_hook_slot(
        &mut state.0.borrow_mut(),
        id,
        &scope,
        index,
        HookSlot::Subscription(slot),
    )?;
    Ok(result)
}

fn client_subscribe(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let [contract, input, callback, ..] = args else {
        return Err(type_error(
            "subscribe requires a contract, input and callback",
        ));
    };
    let callback = callback
        .as_object()
        .and_then(JsFunction::from_object)
        .ok_or_else(|| type_error("subscription callback required"))?;
    let (closed, signal) = if let Some(options) = args.get(3).and_then(JsValue::as_object) {
        let closed = options
            .get(js_string!("onClosed"), context)?
            .as_object()
            .and_then(JsFunction::from_object);
        let signal_value = options.get(js_string!("signal"), context)?;
        let signal = abort_signal_id(&signal_value, context)?;
        (closed, signal)
    } else {
        (None, None)
    };
    let operation_id = HostStateHandle::get(context)?
        .0
        .borrow_mut()
        .allocate_operation_id();
    let (promise, ready) = JsPromise::new_pending(context);
    start_subscription(
        operation_id,
        contract,
        input,
        SubscriptionObserver::Client { callback, closed },
        Some(ready),
        signal,
        context,
    )?;
    subscription_handle(operation_id, promise, context)
}

/// A callable that releases the subscription, with the SDK's `ready` and `release`.
pub(crate) fn subscription_handle(
    operation_id: u64,
    promise: JsPromise,
    context: &mut Context,
) -> JsResult<JsValue> {
    let release = |as_promise, context: &mut Context| {
        NativeFunction::from_copy_closure_with_captures(
            |_, _, (id, as_promise): &(u64, bool), context| {
                let state = HostStateHandle::get(context)?;
                let mut data = state.0.borrow_mut();
                let mut ready = None;
                if matches!(
                    data.pending_operations.get(id),
                    Some(PendingOperation::Subscription(_))
                ) {
                    if let Some(PendingOperation::Subscription(operation)) = data
                        .pending_operations
                        .insert(*id, PendingOperation::Releasing(None))
                    {
                        ready = operation.ready;
                    }
                    data.host.cancel_rpc(*id);
                }
                let result = if !*as_promise {
                    JsValue::undefined()
                } else if let Some(PendingOperation::Releasing(waiter)) =
                    data.pending_operations.get_mut(id)
                {
                    // Concurrent release calls share the same transport acknowledgement.
                    waiter
                        .get_or_insert_with(|| JsPromise::new_pending(context))
                        .0
                        .clone()
                        .into()
                } else {
                    JsPromise::from_result(Ok::<_, JsError>(JsValue::undefined()), context)?.into()
                };
                drop(data);
                if let Some(ready) = ready {
                    let error = type_error("Subscription released").into_opaque(context)?;
                    ready
                        .reject
                        .call(&JsValue::undefined(), &[error], context)?;
                }
                Ok(result)
            },
            (operation_id, as_promise),
        )
        .to_js_function(context.realm())
    };
    let handle = release(false, context);
    let release = release(true, context);
    handle.create_data_property_or_throw(js_string!("ready"), promise, context)?;
    handle.create_data_property_or_throw(js_string!("release"), release, context)?;
    Ok(handle.into())
}

pub(crate) fn deliver_subscription(
    operation_id: u64,
    event: Result<RpcSubscriptionEvent, &'static str>,
    context: &mut Context,
) -> JsResult<()> {
    let state = HostStateHandle::get(context)?;
    let mut data = state.0.borrow_mut();
    let event = event.unwrap_or_else(|message| {
        if matches!(
            data.pending_operations.get(&operation_id),
            Some(PendingOperation::Subscription(_))
        ) {
            data.host.cancel_rpc(operation_id);
        }
        RpcSubscriptionEvent::Closed(Some(message.into()))
    });
    if matches!(
        data.pending_operations.get(&operation_id),
        Some(PendingOperation::Releasing(_))
    ) {
        // Ignore queued events during cancellation and suppress onClosed for local release.
        if let RpcSubscriptionEvent::Closed(reason) = event
            && let Some(PendingOperation::Releasing(Some((_, waiter)))) =
                data.pending_operations.remove(&operation_id)
        {
            drop(data);
            if let Some(reason) = reason {
                let error = type_error(reason).into_opaque(context)?;
                waiter
                    .reject
                    .call(&JsValue::undefined(), &[error], context)?;
            } else {
                waiter.resolve.call(&JsValue::undefined(), &[], context)?;
            }
        }
        return Ok(());
    }
    let Some(PendingOperation::Subscription(mut operation)) =
        data.pending_operations.remove(&operation_id)
    else {
        return Ok(());
    };
    drop(data);
    let mut payload = None;
    let mut error = None;
    let mut closed = false;
    match event {
        RpcSubscriptionEvent::Ready => {}
        RpcSubscriptionEvent::Event(value) => {
            match crate::runtime::rpc_js_value(&operation.schema, value, context) {
                Ok(value) => payload = Some(value),
                Err(reason) => {
                    state.0.borrow().host.cancel_rpc(operation_id);
                    closed = true;
                    error = Some(reason.into_opaque(context)?);
                }
            }
        }
        RpcSubscriptionEvent::Closed(reason) => {
            closed = true;
            if let Some(message) = reason {
                error = Some(type_error(message).into_opaque(context)?);
            }
        }
    }
    if payload.is_none()
        && let Some(ready) = operation.ready.take()
    {
        if let Some(reason) = &error {
            ready
                .reject
                .call(&JsValue::undefined(), std::slice::from_ref(reason), context)?;
        } else {
            ready.resolve.call(&JsValue::undefined(), &[], context)?;
        }
    }
    let callback = match &operation.observer {
        SubscriptionObserver::Hook(id, scope, index) => {
            let status = if error.is_some() {
                "error"
            } else if closed {
                "closed"
            } else {
                "live"
            };
            let mut data = state.0.borrow_mut();
            let Some(HookSlot::Subscription(slot)) = data
                .hooks
                .get_mut(&hook_scope(*id, scope))
                .and_then(|slots| slots.get_mut(*index))
            else {
                return Ok(());
            };
            if slot.operation_id != operation_id {
                return Ok(());
            }
            if payload.is_none() {
                slot.status = subscription_status(status, error, context);
            }
            let callback = slot.callback.clone();
            // Callbacks can mutate closure state. Reconcile the resulting tree before publishing.
            data.dirty_instances.insert(*id);
            Some(callback)
        }
        SubscriptionObserver::Client {
            callback,
            closed: on_closed,
        } => {
            if closed {
                let mut options = ObjectInitializer::new(context);
                if let Some(reason) = error {
                    options.property(js_string!("error"), reason, Attribute::all());
                }
                payload = Some(options.build().into());
                on_closed.clone()
            } else {
                Some(callback.clone())
            }
        }
    };
    // Restore the operation before calling JS so the callback can unsubscribe itself.
    if !closed {
        state
            .0
            .borrow_mut()
            .pending_operations
            .insert(operation_id, PendingOperation::Subscription(operation));
    }
    if let (Some(callback), Some(payload)) = (callback, payload) {
        callback.call(&JsValue::undefined(), &[payload], context)?;
    }
    Ok(())
}
