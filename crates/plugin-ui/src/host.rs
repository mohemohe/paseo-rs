use crate::PluginSchemaShape;
use crate::runtime::WorkerCommand;
use crate::types::{
    AgentEventSink, AgentListInvocation, AttachmentSourceContribution,
    CommandCenterItemContribution, ComposerPillContribution, ConsoleStream, HostCompletion,
    PanelRenderInput, PluginAgent, PluginAgentSubscriptionEvent, PluginAgentUpdate,
    PluginClientHost, PluginContributions, PluginIcon, PluginUiEvent, RpcEventSink, RpcInvocation,
    RpcSubscriptionEvent, SettingsScreenContribution, SharedStateHandle, TimelineRenderInput,
    TimelineRendererRegistration, WorkspacePanelContribution, emit_event, replace_contributions,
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
    Url,
    Array(JsObject),
    Unknown,
    Void,
    Uint8Array,
    Union(Vec<JsObject>),
    Object(BTreeMap<String, JsObject>),
}

#[derive(Clone, Trace, Finalize, JsData)]
struct AbortControllerData {
    id: u64,
}

#[derive(Clone, Trace, Finalize, JsData)]
struct AbortSignalData {
    id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegistrationKind {
    TimelineRenderer,
    WorkspacePanel,
    Screen,
    SidebarHeaderItem,
    SettingsScreen,
    CommandCenterItem,
    AttachmentSource,
    ComposerPill,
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

pub(crate) struct CommandCenterRegistration {
    pub registration_id: u64,
    pub metadata: CommandCenterItemContribution,
    pub on_select: JsFunction,
}

pub(crate) struct ComposerPillRegistration {
    pub registration_id: u64,
    pub metadata: ComposerPillContribution,
    pub on_press: JsFunction,
}

pub(crate) enum PendingOperation {
    Rpc {
        resolvers: ResolvingFunctions,
        output: PluginSchemaShape,
        method: String,
    },
    Agents(AgentsOperation),
    Subscription(SubscriptionOperation),
    Releasing(Option<(JsPromise, ResolvingFunctions)>),
}

impl PendingOperation {
    fn abort_signal(&self) -> Option<u64> {
        match self {
            Self::Rpc { .. } | Self::Releasing(_) => None,
            Self::Subscription(operation) => operation.abort_signal,
            Self::Agents(operation) => operation.abort_signal,
        }
    }
}

pub(crate) struct AgentsOperation {
    pub resolvers: Option<ResolvingFunctions>,
    pub abort_signal: Option<u64>,
    pub subscription_requested: bool,
    pub snapshot: Option<JsFunction>,
    pub update: Option<JsFunction>,
    pub queued: Vec<PluginAgentSubscriptionEvent>,
    pub resolved: bool,
}

#[derive(Clone)]
pub(crate) struct MutationSlot {
    pub data: JsValue,
    pub error: JsValue,
    pub is_pending: bool,
    pub generation: u64,
    pub mutation_fn: JsFunction,
    pub mutate: JsFunction,
}

#[derive(Clone)]
pub(crate) enum HookSlot {
    State { value: JsValue, setter: JsFunction },
    Memo { value: JsValue, deps: Vec<JsValue> },
    Callback { value: JsValue, deps: Vec<JsValue> },
    Workspace { value: JsValue },
    Mutation(MutationSlot),
    Subscription(SubscriptionSlot),
    Settings { id: String, state: JsObject },
}

pub(crate) struct TimelineRenderer {
    pub registration_id: u64,
    pub metadata: TimelineRendererRegistration,
    pub schema: JsObject,
    pub component: JsFunction,
}

pub(crate) struct ComponentInstance {
    pub timeline: Option<(Arc<TimelineRenderInput>, JsObject)>,
    pub id: u64,
    pub registration_id: u64,
    pub panel_id: String,
    pub component: JsFunction,
    pub input: PanelRenderInput,
    pub revision: u64,
    pub hook_slots: Vec<HookSlot>,
    pub retained_handlers: BTreeSet<u64>,
    pub event_handlers: BTreeMap<u64, JsFunction>,
    pub last_tree: Option<crate::types::NeutralUiTree>,
}

pub(crate) struct RenderingState {
    pub instance_id: u64,
    pub hook_cursor: usize,
    pub input: PanelRenderInput,
}

/// Rust-only host state stored in Boa's HostDefined slot. It is accessed only
/// on the dedicated Boa worker thread.
pub(crate) struct PluginClientHostState {
    pub host: Arc<dyn PluginClientHost>,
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
    pub warned_popover: bool,
    pub screens: BTreeMap<u64, ComponentRegistration<crate::PluginScreen>>,
    pub sidebar_header_items: BTreeMap<u64, ComponentRegistration<crate::PluginSidebarHeaderItem>>,
    pub settings_screens: BTreeMap<u64, ComponentRegistration<SettingsScreenContribution>>,
    pub command_center_items: BTreeMap<String, CommandCenterRegistration>,
    attachment_sources: BTreeMap<u64, AttachmentSourceContribution>,
    pub composer_pills: BTreeMap<String, ComposerPillRegistration>,
    pub pending_operations: BTreeMap<u64, PendingOperation>,
    pub aborted_signals: BTreeSet<u64>,
    pub instances: BTreeMap<u64, ComponentInstance>,
    pub rendering: Option<RenderingState>,
    pub dirty_instances: BTreeSet<u64>,
    pub next_registration_id: u64,
    pub next_abort_id: u64,
    pub next_instance_id: u64,
}

impl PluginClientHostState {
    pub fn new(
        host: Arc<dyn PluginClientHost>,
        commands: Sender<WorkerCommand>,
        shared: SharedStateHandle,
        shallow_equal: JsFunction,
    ) -> Self {
        Self {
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
            warned_popover: false,
            screens: BTreeMap::new(),
            sidebar_header_items: BTreeMap::new(),
            settings_screens: BTreeMap::new(),
            command_center_items: BTreeMap::new(),
            attachment_sources: BTreeMap::new(),
            composer_pills: BTreeMap::new(),
            pending_operations: BTreeMap::new(),
            aborted_signals: BTreeSet::new(),
            instances: BTreeMap::new(),
            rendering: None,
            dirty_instances: BTreeSet::new(),
            next_registration_id: 1,
            next_abort_id: 1,
            next_instance_id: 1,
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
            workspace_panels: self
                .workspace_panels
                .values()
                .map(|panel| panel.metadata.clone())
                .collect(),
            command_center_items: self
                .command_center_items
                .values()
                .map(|item| item.metadata.clone())
                .collect(),
            attachment_sources: self.attachment_sources.values().cloned().collect(),
            composer_pills: self
                .composer_pills
                .values()
                .map(|pill| pill.metadata.clone())
                .collect(),
        }
    }

    pub fn publish_contributions(&self) {
        replace_contributions(&self.shared, self.contribution_snapshot());
    }

    pub fn unmount_instance(&mut self, id: u64) {
        self.dirty_instances.remove(&id);
        if let Some(instance) = self.instances.remove(&id) {
            cancel_removed_subscriptions(&instance.hook_slots, &[], self);
        }
    }

    pub fn rollback_contributions(&mut self) {
        self.registrations.clear();
        self.timeline_renderers.clear();
        self.workspace_panels.clear();
        self.screens.clear();
        self.sidebar_header_items.clear();
        self.settings_screens.clear();
        self.command_center_items.clear();
        self.attachment_sources.clear();
        self.composer_pills.clear();
        self.instances.clear();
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
            &["useWorkspace", "useRpc", "useSubscription", "useSettings"],
            init_client_module,
            context,
        )),
        HOST_PLUGIN_CLIENT_UI | HOST_PLUGIN_CLIENT_REACT_NATIVE => Ok(create_synthetic_module(
            specifier,
            CLIENT_UI_COMPONENTS,
            init_client_ui_module,
            context,
        )),
        HOST_REACT => Ok(create_synthetic_module(
            specifier,
            &[
                "useState",
                "useMemo",
                "useCallback",
                "createElement",
                "default",
            ],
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
            &[
                "View",
                "Text",
                "Pressable",
                "ScrollView",
                "ActivityIndicator",
                "Platform",
                "Linking",
                "StyleSheet",
            ],
            init_react_native_module,
            context,
        )),
        HOST_REACT_QUERY => Ok(create_synthetic_module(
            specifier,
            &["useMutation"],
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
    module.set_export(&js_string!("defineSubscription"), define_rpc.into())?;
    module.set_export(
        &js_string!("defineSettings"),
        context.eval(boa_engine::Source::from_bytes(DEFINE_SETTINGS))?,
    )?;
    let unsupported = NativeFunction::from_copy_closure(|_, _, _| {
        Err(type_error("settingsRpc is unavailable on this daemon"))
    });
    module.set_export(
        &js_string!("settingsRpc"),
        unsupported.to_js_function(context.realm()).into(),
    )?;
    Ok(())
}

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
const DEVICE_SETTINGS_HOOK: &str = r#"((defineSettings, useDeviceState, storage) => definition => {
    const { id, scope, version, schema } = defineSettings(definition);
    if (scope !== "device") throw new Error("settingsRpc is unavailable on this daemon");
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
    let (instance_id, index) = next_hook(context)?;
    let handle = HostStateHandle::get(context)?;
    let mut host = handle.0.borrow_mut();
    let slots = &mut host
        .instances
        .get_mut(&instance_id)
        .ok_or_else(|| type_error("component instance is unavailable"))?
        .hook_slots;
    if let Some(HookSlot::Settings { id: old, state }) = slots.get(index)
        && old == &id
    {
        return Ok(state.clone().into());
    }
    let state = ObjectInitializer::new(context).build();
    let slot = HookSlot::Settings {
        id,
        state: state.clone(),
    };
    if index == slots.len() {
        slots.push(slot);
    } else {
        slots[index] = slot;
    }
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
            let mut state = state.0.borrow_mut();
            let PluginClientHostState {
                instances,
                dirty_instances,
                ..
            } = &mut *state;
            for instance in instances.values() {
                if instance
                    .hook_slots
                    .iter()
                    .any(|slot| matches!(slot, HookSlot::Settings { id: key, .. } if key == &id))
                {
                    dirty_instances.insert(instance.id);
                }
            }
            Ok(JsValue::undefined())
        }
        _ => Err(type_error("Invalid settings operation")),
    }
}

fn init_client_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    let factory = context.eval(boa_engine::Source::from_bytes(DEVICE_SETTINGS_HOOK))?;
    let define = context.eval(boa_engine::Source::from_bytes(DEFINE_SETTINGS))?;
    let state = NativeFunction::from_copy_closure(use_device_state).to_js_function(context.realm());
    let storage =
        NativeFunction::from_copy_closure(device_settings_storage).to_js_function(context.realm());
    let hook = factory
        .as_callable()
        .ok_or_else(|| type_error("invalid settings hook"))?
        .call(
            &JsValue::undefined(),
            &[define, state.into(), storage.into()],
            context,
        )?;
    module.set_export(&js_string!("useSettings"), hook)?;
    for (name, function) in [
        ("useWorkspace", use_workspace as NativeCallback),
        ("useRpc", use_rpc as NativeCallback),
        ("useSubscription", use_subscription as NativeCallback),
    ] {
        let function = NativeFunction::from_copy_closure(function).to_js_function(context.realm());
        module.set_export(&JsString::from(name), function.into())?;
    }
    Ok(())
}

const CLIENT_UI_COMPONENTS: &[&str] = &[
    "Markdown",
    "SidebarRow",
    "ExternalLink",
    "SettingsSection",
    "SettingsAction",
    "SettingsSwitch",
    "ProviderIcon",
];

fn init_client_ui_module(module: &SyntheticModule, _context: &mut Context) -> JsResult<()> {
    for &name in CLIENT_UI_COMPONENTS {
        module.set_export(&JsString::from(name), JsString::from(name).into())?;
    }
    Ok(())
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
    for name in [
        "View",
        "Text",
        "Pressable",
        "ScrollView",
        "ActivityIndicator",
    ] {
        module.set_export(&JsString::from(name), JsString::from(name).into())?;
    }
    let platform = ObjectInitializer::new(context)
        .property(js_string!("OS"), js_string!("macos"), Attribute::all())
        .build();
    module.set_export(&js_string!("Platform"), platform.into())?;
    let linking = ObjectInitializer::new(context)
        .function(
            NativeFunction::from_copy_closure(open_external_url),
            js_string!("openURL"),
            1,
        )
        .build();
    module.set_export(&js_string!("Linking"), linking.into())?;
    let mut stylesheet = ObjectInitializer::new(context);
    stylesheet.function(
        NativeFunction::from_copy_closure(|_, args, _| {
            Ok(args.first().cloned().unwrap_or_else(JsValue::undefined))
        }),
        js_string!("create"),
        1,
    );
    module.set_export(&js_string!("StyleSheet"), stylesheet.build().into())?;
    Ok(())
}

fn init_react_query_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    let function = NativeFunction::from_copy_closure(use_mutation).to_js_function(context.realm());
    module.set_export(&js_string!("useMutation"), function.into())?;
    Ok(())
}

fn init_react_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    for (name, function) in [
        ("useState", use_state as NativeCallback),
        ("useMemo", use_memo as NativeCallback),
        ("useCallback", use_callback as NativeCallback),
        ("createElement", jsx_create_element as NativeCallback),
    ] {
        let function = NativeFunction::from_copy_closure(function).to_js_function(context.realm());
        module.set_export(&JsString::from(name), function.into())?;
    }
    let mut react = ObjectInitializer::new(context);
    react.function(
        NativeFunction::from_copy_closure(use_state),
        js_string!("useState"),
        1,
    );
    react.function(
        NativeFunction::from_copy_closure(use_memo),
        js_string!("useMemo"),
        2,
    );
    react.function(
        NativeFunction::from_copy_closure(use_callback),
        js_string!("useCallback"),
        2,
    );
    react.function(
        NativeFunction::from_copy_closure(jsx_create_element),
        js_string!("createElement"),
        2,
    );
    module.set_export(&js_string!("default"), react.build().into())?;
    Ok(())
}

const ZOD_EXPORTS: &[(&str, NativeCallback)] = &[
    ("object", z_object),
    ("array", z_array),
    ("number", z_number),
    ("string", z_string),
    ("boolean", z_boolean),
    ("null", z_null),
    ("void", z_void),
    ("unknown", z_unknown),
    ("any", z_unknown),
    ("instanceof", z_instanceof),
    ("union", z_union),
];

fn init_zod_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    let z = JsObject::with_object_proto(context.intrinsics());
    for &(name, function) in ZOD_EXPORTS {
        let function = NativeFunction::from_copy_closure(function).to_js_function(context.realm());
        z.create_data_property_or_throw(JsString::from(name), function.clone(), context)?;
        module.set_export(&JsString::from(name), function.into())?;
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

fn create_zod_schema(kind: ZodSchemaKind, context: &mut Context) -> JsObject {
    let is_string = matches!(kind, ZodSchemaKind::String);
    let number = matches!(kind, ZodSchemaKind::Number);
    let mut schema = ObjectInitializer::with_native_data(ZodSchemaData { kind }, context);
    if number {
        schema.function(
            NativeFunction::from_copy_closure(z_int),
            js_string!("int"),
            0,
        );
    }
    if is_string {
        schema.function(
            NativeFunction::from_copy_closure(z_url),
            js_string!("url"),
            0,
        );
    }
    schema.function(
        NativeFunction::from_copy_closure(zod_parse),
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
    schema.function(
        NativeFunction::from_copy_closure(z_default),
        js_string!("default"),
        1,
    );
    schema.function(
        NativeFunction::from_copy_closure(z_optional),
        js_string!("optional"),
        0,
    );
    schema.function(
        NativeFunction::from_copy_closure(z_nullable),
        js_string!("nullable"),
        0,
    );
    schema.function(
        NativeFunction::from_copy_closure(z_nullish),
        js_string!("nullish"),
        0,
    );
    schema.build()
}

fn z_default(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let inner = this
        .as_object()
        .ok_or_else(|| type_error("expected schema"))?;
    let fallback = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let literal = if fallback.as_callable().is_some() {
        None
    } else {
        fallback.to_json(context)?
    };
    Ok(create_zod_schema(ZodSchemaKind::Default(inner, fallback, literal), context).into())
}

fn z_optional(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let inner = this
        .as_object()
        .ok_or_else(|| type_error("expected schema"))?;
    Ok(create_zod_schema(ZodSchemaKind::Optional(inner), context).into())
}

fn z_nullable(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let inner = this
        .as_object()
        .ok_or_else(|| type_error("expected schema"))?;
    Ok(create_zod_schema(ZodSchemaKind::Nullable(inner), context).into())
}

fn z_nullish(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    z_optional(&z_nullable(this, args, context)?, args, context)
}

fn z_object(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let Some(shape_object) = shape.as_object() else {
        return Err(type_error("z.object expects an object shape"));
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
    Ok(create_zod_schema(ZodSchemaKind::Object(fields), context).into())
}

fn z_schema_object(value: &JsValue) -> JsResult<JsObject> {
    value
        .as_object()
        .filter(|object| object.downcast_ref::<ZodSchemaData>().is_some())
        .ok_or_else(|| type_error("expected a supported zod schema"))
}

fn z_array(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let item = args
        .first()
        .ok_or_else(|| type_error("z.array expects an item schema"))?;
    Ok(create_zod_schema(ZodSchemaKind::Array(z_schema_object(item)?), context).into())
}

fn z_url(_this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(ZodSchemaKind::Url, context).into())
}

fn z_number(_this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(ZodSchemaKind::Number, context).into())
}

fn z_int(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(ZodSchemaKind::Integer, context).into())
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
        let option = array
            .get(index, context)?
            .as_object()
            .filter(|object| object.is::<ZodSchemaData>())
            .ok_or_else(|| type_error("z.union expects an array of schemas"))?;
        options.push(option);
    }
    Ok(create_zod_schema(ZodSchemaKind::Union(options), context).into())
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

// Defaults can be JS functions, so resolve them on the Boa worker before
// validating against the serializable schema. Never mutate the caller's object.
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
        ZodSchemaKind::Nullable(inner) | ZodSchemaKind::Optional(inner) => {
            resolve_defaults(inner, input, context)
        }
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
        ZodSchemaKind::Object(fields) => {
            let Some(source) = input.as_object().filter(|object| !object.is_array()) else {
                return Ok(input);
            };
            let result = JsObject::with_object_proto(context.intrinsics());
            for (key, field) in fields {
                let name = JsString::from(key.as_str());
                let value = source.get(name.clone(), context)?;
                let value = resolve_defaults(field, value, context)?;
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
    match &data.kind {
        ZodSchemaKind::Default(inner, _, None) => schema_shape_from_object(inner),
        ZodSchemaKind::Nullable(inner) => Ok(PluginSchemaShape::Nullable {
            inner: Box::new(schema_shape_from_object(inner)?),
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
        ZodSchemaKind::Array(item) => Ok(PluginSchemaShape::Array(Box::new(
            schema_shape_from_object(item)?,
        ))),
        ZodSchemaKind::Optional(inner) => Ok(PluginSchemaShape::Optional(Box::new(
            schema_shape_from_object(inner)?,
        ))),
        ZodSchemaKind::Default(inner, _, Some(value)) => Ok(PluginSchemaShape::Default(
            Box::new(schema_shape_from_object(inner)?),
            value.clone(),
        )),
        ZodSchemaKind::Object(fields) => {
            let mut shape = BTreeMap::new();
            for (name, object) in fields {
                shape.insert(name.clone(), schema_shape_from_object(object)?);
            }
            Ok(PluginSchemaShape::Object { fields: shape })
        }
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

fn jsx_create_element(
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
    let constructor = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_copy_closure(abort_controller_constructor),
    )
    .name(js_string!("AbortController"))
    .length(0)
    .constructor(true)
    .build();
    context.register_global_property(js_string!("AbortController"), constructor, Attribute::all())
}

fn abort_controller_constructor(
    _this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let id = {
        let mut state = state.0.borrow_mut();
        let id = state.next_abort_id;
        state.next_abort_id += 1;
        id
    };
    let signal = {
        let mut signal = ObjectInitializer::with_native_data(AbortSignalData { id }, context);
        signal.build()
    };
    let mut controller = ObjectInitializer::with_native_data(AbortControllerData { id }, context);
    controller.property(js_string!("signal"), signal, Attribute::all());
    controller.function(
        NativeFunction::from_copy_closure(abort_controller_abort),
        js_string!("abort"),
        0,
    );
    Ok(controller.build().into())
}

fn abort_controller_abort(
    this: &JsValue,
    _args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(object) = this.as_object() else {
        return Err(type_error(
            "AbortController.abort called without a controller",
        ));
    };
    let Some(data) = object.downcast_ref::<AbortControllerData>() else {
        return Err(type_error(
            "AbortController.abort called with an incompatible receiver",
        ));
    };
    let abort_id = data.id;
    let state = HostStateHandle::get(context)?;
    let (host, cancellations, rejections) = {
        let mut state = state.0.borrow_mut();
        state.aborted_signals.insert(abort_id);
        let mut cancellations = Vec::new();
        let mut rejections = Vec::new();
        let operation_ids = state
            .pending_operations
            .iter()
            .filter_map(|(id, operation)| {
                (operation.abort_signal() == Some(abort_id)).then_some(*id)
            })
            .collect::<Vec<_>>();
        for operation_id in operation_ids {
            if let Some(operation) = state.pending_operations.remove(&operation_id) {
                if let PendingOperation::Subscription(mut subscription) = operation {
                    state.host.cancel_rpc(operation_id);
                    if let Some(ready) = subscription.ready.take() {
                        rejections.push((ready, "Subscription released"));
                    }
                    continue;
                }
                cancellations.push(operation_id);
                if let PendingOperation::Agents(mut agents) = operation
                    && let Some(resolvers) = agents.resolvers.take()
                {
                    rejections.push((resolvers, "agents.list operation aborted"));
                }
            }
        }
        (state.host.clone(), cancellations, rejections)
    };
    for operation_id in cancellations {
        host.cancel_agents_list(operation_id);
    }
    for (resolvers, message) in rejections {
        let error: JsError = JsNativeError::typ().with_message(message).into();
        let error = error.into_opaque(context)?;
        let _ = resolvers
            .reject
            .call(&JsValue::undefined(), &[error], context);
    }
    Ok(JsValue::undefined())
}

// ---- client context and contribution registry ---------------------------

fn register_surface(
    _this: &JsValue,
    args: &[JsValue],
    sidebar: &bool,
    context: &mut Context,
) -> JsResult<JsValue> {
    let (kind, name) = if *sidebar {
        (RegistrationKind::SidebarHeaderItem, "sidebar header item")
    } else {
        (RegistrationKind::Screen, "screen")
    };
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("expected { id, title, Component }"))?;
    let id = required_string(&source, "id", context)?.trim().to_owned();
    if !valid_contribution_id(&id) {
        return Err(type_error(format!("Invalid {name} id: {id}")));
    }
    let value = source.get(js_string!("title"), context)?;
    let title = value
        .as_string()
        .map(|s| s.to_std_string_escaped().trim().to_owned())
        .filter(|s| !s.is_empty());
    if title.is_none() && (*sidebar || !value.is_callable()) {
        return Err(type_error(format!("Invalid {name} title: {id}")));
    }
    let object = source
        .get(js_string!("Component"), context)?
        .as_object()
        .ok_or_else(|| type_error(format!("{name} {id} is not a component")))?;
    let component = if let Some(function) = JsFunction::from_object(object.clone()) {
        function
    } else if object.has_property(js_string!("$$typeof"), context)? {
        // React wrappers are valid registrations. Resolve memo/forwardRef at render time.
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
        .to_js_function(context.realm())
    } else {
        return Err(type_error(format!("{name} {id} is not a component")));
    };
    let snapshot = ObjectInitializer::new(context)
        .property(js_string!("title"), value, Attribute::all())
        .build();
    let handle = HostStateHandle::get(context)?;
    let mut state = handle.0.borrow_mut();
    ensure_unique_contribution(&state, kind, &id)?;
    let registration_id = state.allocate_registration_id();
    if *sidebar {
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
    } else {
        state.screens.insert(
            registration_id,
            ComponentRegistration {
                registration_id,
                metadata: crate::PluginScreen { id, title },
                component,
            },
        );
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

pub(crate) fn create_client_context(context: &mut Context) -> JsResult<JsObject> {
    let agents = {
        let mut agents = ObjectInitializer::new(context);
        agents.function(
            NativeFunction::from_copy_closure(agents_list),
            js_string!("list"),
            1,
        );
        agents.build()
    };
    let paseo = {
        let mut paseo = ObjectInitializer::new(context);
        paseo.property(js_string!("agents"), agents, Attribute::all());
        paseo.build()
    };
    let mut client = ObjectInitializer::new(context);
    client.function(
        NativeFunction::from_copy_closure(add_settings_screen),
        js_string!("addSettingsScreen"),
        1,
    );
    client.function(
        NativeFunction::from_copy_closure(add_timeline_renderer),
        js_string!("addTimelineRenderer"),
        1,
    );
    client.function(
        NativeFunction::from_copy_closure(add_workspace_panel),
        js_string!("addWorkspacePanel"),
        1,
    );
    client.function(
        NativeFunction::from_copy_closure(add_agent_panel),
        js_string!("addAgentPanel"),
        1,
    );
    client.function(
        NativeFunction::from_copy_closure(add_command_center_item),
        js_string!("addCommandCenterItem"),
        1,
    );
    client.function(
        NativeFunction::from_copy_closure(add_attachment_source),
        js_string!("addAttachmentSource"),
        1,
    );
    client.function(
        NativeFunction::from_copy_closure(add_composer_pill),
        js_string!("addComposerPill"),
        1,
    );
    client.function(
        NativeFunction::from_copy_closure(client_open_panel),
        js_string!("openPanel"),
        2,
    );
    client.function(
        NativeFunction::from_copy_closure(client_subscribe),
        js_string!("subscribe"),
        3,
    );
    client.property(js_string!("paseo"), paseo, Attribute::all());
    for (name, sidebar) in [("addScreen", false), ("addSidebarHeaderItem", true)] {
        client.function(
            NativeFunction::from_copy_closure_with_captures(register_surface, sidebar),
            JsString::from(name),
            1,
        );
    }
    Ok(client.build())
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

fn registration_remover(id: u64, context: &mut Context) -> JsValue {
    NativeFunction::from_copy_closure_with_captures(registration_remove, (id,))
        .to_js_function(context.realm())
        .into()
}

fn valid_contribution_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z'))
        && bytes.all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

fn required_string(object: &JsObject, name: &str, context: &mut Context) -> JsResult<String> {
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
            return Err(type_error("contribution icon name must not be empty"));
        }
        return Ok(Some(PluginIcon::Named(name)));
    }
    let Some(icon_object) = icon.as_object() else {
        return Err(type_error(
            "contribution icon must be a string or an inline SVG object",
        ));
    };
    let svg = icon_object.get(js_string!("svg"), context)?;
    let Some(svg) = svg.as_string() else {
        return Err(type_error("inline icon must contain a string svg field"));
    };
    let svg = svg.to_std_string_escaped();
    validate_inline_svg(&svg)
        .map_err(|message| type_error(format!("invalid inline icon: {message}")))?;
    Ok(Some(PluginIcon::InlineSvg(svg)))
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
) -> JsResult<(WorkspacePanelContribution, JsFunction)> {
    let id = required_string(source, "id", context)?;
    if !valid_contribution_id(&id) {
        return Err(type_error(format!("Invalid contribution ID: {id}")));
    }
    let title = required_string(source, "title", context)?;
    let icon = parse_icon(source, context)?;
    let locations_value = source.get(js_string!("locations"), context)?;
    let mut locations = Vec::new();
    if locations_value.is_undefined() || locations_value.is_null() {
        locations.push("workspace".to_owned());
    } else {
        let Some(array) = locations_value.as_object().filter(|array| array.is_array()) else {
            return Err(type_error("workspace panel locations must be an array"));
        };
        let length = array
            .get(js_string!("length"), context)?
            .to_length(context)?;
        for index in 0..length {
            let value = array.get(index, context)?;
            let Some(value) = value.as_string() else {
                return Err(type_error("workspace panel locations must contain strings"));
            };
            let location = value.to_std_string_escaped();
            if !matches!(location.as_str(), "workspace" | "explorer") {
                return Err(type_error(format!(
                    "Invalid workspace panel location {location:?}"
                )));
            }
            if locations.contains(&location) {
                return Err(type_error(format!(
                    "Duplicate workspace panel location {location:?}"
                )));
            }
            locations.push(location);
        }
    }
    if locations.is_empty() {
        return Err(type_error("workspace panel requires at least one location"));
    }
    let component = extract_function(source, "Component", context)?;
    Ok((
        WorkspacePanelContribution {
            id,
            title,
            icon,
            context: panel_context,
            locations,
        },
        component,
    ))
}

fn validate_command_center_item(
    source: &JsObject,
    context: &mut Context,
) -> JsResult<(CommandCenterItemContribution, JsFunction)> {
    let id = required_string(source, "id", context)?;
    if !valid_contribution_id(&id) {
        return Err(type_error(format!("Invalid contribution ID: {id}")));
    }
    let title = required_string(source, "title", context)?;
    let icon = parse_icon(source, context)?;
    let context_value =
        optional_string(source, "context", context)?.unwrap_or_else(|| "workspace".to_owned());
    if context_value != "workspace" {
        return Err(type_error(
            "command-center items support only context \"workspace\"",
        ));
    }
    let on_select = extract_function(source, "onSelect", context)?;
    Ok((
        CommandCenterItemContribution {
            id,
            title,
            icon,
            context: context_value,
        },
        on_select,
    ))
}

fn validate_composer_pill(
    source: &JsObject,
    registration_id: u64,
    runtime_generation: u64,
    context: &mut Context,
) -> JsResult<(ComposerPillRegistration,)> {
    let id = required_string(source, "id", context)?;
    if !valid_contribution_id(&id) {
        return Err(type_error(format!("Invalid contribution ID: {id}")));
    }
    let workspace_id = required_string(source, "workspaceId", context)?;
    let agent_id = required_string(source, "agentId", context)?;
    let button = source.get(js_string!("button"), context)?;
    let Some(button) = button.as_object() else {
        return Err(type_error("composer pill requires a button object"));
    };
    let title = required_string(&button, "title", context)?;
    let icon = parse_icon(&button, context)?;
    let label = optional_string(&button, "label", context)?;
    let behavior = button.get(js_string!("behavior"), context)?;
    let Some(behavior) = behavior.as_object() else {
        return Err(type_error(
            "composer pill button requires a behavior object",
        ));
    };
    let kind = required_string(&behavior, "kind", context)?;
    if kind != "action" {
        return Err(type_error(
            "composer pill supports only behavior kind \"action\"",
        ));
    }
    let on_press = extract_function(&behavior, "onPress", context)?;
    let key = format!("pill-{runtime_generation}-{registration_id}");
    Ok((ComposerPillRegistration {
        registration_id,
        metadata: ComposerPillContribution {
            key,
            id,
            workspace_id,
            agent_id,
            title,
            icon,
            label,
        },
        on_press,
    },))
}

fn ensure_unique_contribution(
    state: &PluginClientHostState,
    kind: RegistrationKind,
    id: &str,
) -> JsResult<()> {
    let duplicate = match kind {
        RegistrationKind::Screen => state.screens.values().any(|r| r.metadata.id == id),
        RegistrationKind::SidebarHeaderItem => state
            .sidebar_header_items
            .values()
            .any(|r| r.metadata.id == id),
        RegistrationKind::WorkspacePanel | RegistrationKind::CommandCenterItem => {
            state.workspace_panels.contains_key(id) || state.command_center_items.contains_key(id)
        }
        RegistrationKind::SettingsScreen => {
            state.settings_screens.values().any(|s| s.metadata.id == id)
        }
        RegistrationKind::AttachmentSource => {
            state.attachment_sources.values().any(|item| item.id == id)
        }
        RegistrationKind::TimelineRenderer => state.timeline_renderers.contains_key(id),
        RegistrationKind::ComposerPill => false,
    };
    if duplicate && kind == RegistrationKind::TimelineRenderer {
        return Err(type_error(format!("Duplicate timeline renderer: {id}")));
    }
    if duplicate && kind == RegistrationKind::SettingsScreen {
        return Err(type_error(format!("Duplicate settings screen: {id}")));
    }
    if duplicate {
        return Err(type_error(format!("Duplicate contribution ID: {id}")));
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
    let id = required_string(&source, "id", context)?.trim().to_owned();
    if !valid_contribution_id(&id) {
        return Err(type_error(format!("Invalid settings screen id: {id}")));
    }
    let title = required_string(&source, "title", context)?
        .trim()
        .to_owned();
    if title.is_empty() {
        return Err(type_error(format!("Invalid settings screen: {id}")));
    }
    let icon = parse_icon(&source, context)?;
    let field = if source.has_property(js_string!("Component"), context)? {
        "Component"
    } else {
        "component"
    };
    let component = extract_function(&source, field, context)?;
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    let kind = RegistrationKind::SettingsScreen;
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
    let value = source.get(js_string!("kind"), context)?;
    let raw = value
        .as_string()
        .ok_or_else(|| type_error("timeline renderer kind must be a string"))?
        .to_std_string_escaped();
    let kind = raw.trim().to_owned();
    if !valid_contribution_id(&kind) {
        return Err(type_error(format!("Invalid timeline renderer kind: {raw}")));
    }
    let version = source
        .get(js_string!("version"), context)?
        .as_number()
        .filter(|n| *n >= 1.0 && n.fract() == 0.0 && *n < u64::MAX as f64)
        .ok_or_else(|| type_error(format!("Timeline renderer {kind} has invalid version")))?
        as u64;
    let key = format!("{kind}/{version}");
    let state = HostStateHandle::get(context)?;
    ensure_unique_contribution(&state.0.borrow(), RegistrationKind::TimelineRenderer, &key)?;
    let no_schema = || type_error(format!("Timeline renderer {key} has no schema"));
    let schema = source
        .get(js_string!("schema"), context)?
        .as_object()
        .ok_or_else(no_schema)?;
    if !schema.get(js_string!("safeParse"), context)?.is_callable() {
        return Err(no_schema());
    }
    let component = extract_function(&source, "Component", context)
        .map_err(|_| type_error(format!("Timeline renderer {key} is not a component")))?;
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
            .ok_or_else(|| type_error("workspace panel context must be a string"))?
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
        return Ok(
            NativeFunction::from_copy_closure(|_, _, _| Ok(JsValue::undefined()))
                .to_js_function(context.realm())
                .into(),
        );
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
    let (metadata, component) = validate_panel(&source, panel_context, context)?;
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
    let (metadata, on_select) = validate_command_center_item(&source, context)?;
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
    let id = required_string(&source, "id", context)?.trim().to_owned();
    if !valid_contribution_id(&id) {
        return Err(type_error(format!("Invalid attachment source ID: {id}")));
    }
    let search = source
        .get(js_string!("search"), context)?
        .as_object()
        .ok_or_else(|| type_error("attachment source requires a search RPC"))?;
    let method = required_string(&search, "name", context)?.trim().to_owned();
    if !valid_rpc_name(&method) {
        return Err(type_error(format!("Invalid plugin RPC method: {method}")));
    }
    let output = search.get(js_string!("output"), context)?;
    let output = (!output.is_undefined())
        .then(|| schema_shape_from_value(&output).map_err(type_error))
        .transpose()?;
    let mut label = |key| {
        let text = required_string(&source, key, context)?.trim().to_owned();
        if text.is_empty() {
            return Err(type_error(format!("attachment source requires {key}")));
        }
        Ok(text)
    };
    let metadata = AttachmentSourceContribution {
        output,
        id,
        title: label("title")?,
        picker_title: label("pickerTitle")?,
        search_placeholder: label("searchPlaceholder")?,
        icon: parse_icon(&source, context)?,
        method,
    };
    let state = HostStateHandle::get(context)?;
    let registration_id = {
        let mut state = state.0.borrow_mut();
        let kind = RegistrationKind::AttachmentSource;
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
    let value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let Some(source) = value.as_object() else {
        return Err(type_error("addComposerPill expects a registration object"));
    };
    let state = HostStateHandle::get(context)?;
    let (registration_id, runtime_generation) = {
        let mut state = state.0.borrow_mut();
        (state.allocate_registration_id(), state.runtime_generation)
    };
    let (pill,) = validate_composer_pill(&source, registration_id, runtime_generation, context)?;
    {
        let mut state = state.0.borrow_mut();
        if state.composer_pills.values().any(|existing| {
            existing.metadata.id == pill.metadata.id
                && existing.metadata.workspace_id == pill.metadata.workspace_id
                && existing.metadata.agent_id == pill.metadata.agent_id
        }) {
            return Err(type_error(format!(
                "Duplicate composer pill contribution {} for workspace {} and agent {}",
                pill.metadata.id, pill.metadata.workspace_id, pill.metadata.agent_id
            )));
        }
        state.composer_pills.insert(pill.metadata.key.clone(), pill);
        state.registrations.insert(
            registration_id,
            Registration {
                kind: RegistrationKind::ComposerPill,
                source,
            },
        );
        state.publish_contributions();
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
        | RegistrationKind::SettingsScreen => {
            state.screens.remove(&id);
            state.sidebar_header_items.remove(&id);
            state
                .timeline_renderers
                .retain(|_, renderer| renderer.registration_id != id);
            state
                .workspace_panels
                .retain(|_, panel| panel.registration_id != id);
            state.settings_screens.remove(&id);
            let disposed_instances = state
                .instances
                .values()
                .filter(|instance| instance.registration_id == id)
                .map(|instance| instance.id)
                .collect::<Vec<_>>();
            for instance_id in disposed_instances {
                state.unmount_instance(instance_id);
            }
        }
        RegistrationKind::CommandCenterItem => {
            state
                .command_center_items
                .retain(|_, item| item.registration_id != id);
        }
        RegistrationKind::AttachmentSource => {
            state.attachment_sources.remove(&id);
        }
        RegistrationKind::ComposerPill => {
            state
                .composer_pills
                .retain(|_, pill| pill.registration_id != id);
        }
    }
    state.publish_contributions();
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
        RegistrationKind::Screen | RegistrationKind::SidebarHeaderItem => {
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
            let (metadata, component) = validate_panel(&candidate, panel_context, context)?;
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
            let (metadata, on_select) = validate_command_center_item(&candidate, context)?;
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
        RegistrationKind::ComposerPill => {
            let runtime_generation = state.0.borrow().runtime_generation;
            let (pill,) = validate_composer_pill(&candidate, *id, runtime_generation, context)?;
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
                existing_pill.metadata.title = pill.metadata.title;
                existing_pill.metadata.icon = pill.metadata.icon;
                existing_pill.metadata.label = pill.metadata.label;
                existing_pill.on_press = pill.on_press;
            }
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

pub(crate) fn command_open_panel(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    open_panel(args, PanelAction::WorkspaceCommand, context)
}

enum PanelAction {
    Client,
    WorkspaceCommand,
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
        // Command callbacks use the selected workspace and only accept a location.
        PanelAction::WorkspaceCommand => (None, None),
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

// ---- agents.list subscription -------------------------------------------

fn agents_list(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let options = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let Some(options) = options.as_object() else {
        return Err(type_error("agents.list expects an options object"));
    };
    let subscribe = !options
        .get(js_string!("subscribe"), context)?
        .is_undefined();
    let signal = options.get(js_string!("signal"), context)?;
    let abort_signal = signal.as_object().and_then(|object| {
        object
            .downcast_ref::<AbortSignalData>()
            .map(|signal| signal.id)
    });
    let (promise, resolvers) = JsPromise::new_pending(context);
    let state = HostStateHandle::get(context)?;
    let (operation_id, host, commands, already_aborted) = {
        let mut state = state.0.borrow_mut();
        if !state.active {
            return Err(type_error("plugin client runtime is no longer active"));
        }
        let operation_id = state.allocate_operation_id();
        let already_aborted = abort_signal
            .map(|id| state.aborted_signals.contains(&id))
            .unwrap_or(false);
        state.pending_operations.insert(
            operation_id,
            PendingOperation::Agents(AgentsOperation {
                resolvers: Some(resolvers),
                abort_signal,
                subscription_requested: subscribe,
                snapshot: None,
                update: None,
                queued: Vec::new(),
                resolved: false,
            }),
        );
        (
            operation_id,
            state.host.clone(),
            state.commands.clone(),
            already_aborted,
        )
    };
    if already_aborted {
        state
            .0
            .borrow_mut()
            .pending_operations
            .remove(&operation_id);
        return Err(type_error("agents.list signal is already aborted"));
    }
    let events = AgentEventSink {
        commands: commands.clone(),
        operation_id,
    };
    let completion_commands = commands.clone();
    let completion = HostCompletion::new(move |result| {
        let _ = completion_commands.send(WorkerCommand::AgentsListCompleted {
            operation_id,
            result,
        });
    });
    host.list_agents(
        AgentListInvocation {
            operation_id,
            subscribe,
        },
        events,
        completion,
    );
    Ok(promise.into())
}

pub(crate) fn create_agents_list_result(
    operation_id: u64,
    context: &mut Context,
) -> JsResult<JsValue> {
    let subscription = {
        let mut subscription = ObjectInitializer::new(context);
        subscription.function(
            NativeFunction::from_copy_closure_with_captures(
                subscription_subscribe,
                (operation_id,),
            ),
            js_string!("subscribe"),
            1,
        );
        subscription.build()
    };
    let mut result = ObjectInitializer::new(context);
    result.property(js_string!("subscription"), subscription, Attribute::all());
    Ok(result.build().into())
}

fn subscription_subscribe(
    _this: &JsValue,
    args: &[JsValue],
    (operation_id,): &(u64,),
    context: &mut Context,
) -> JsResult<JsValue> {
    let callbacks = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let Some(callbacks) = callbacks.as_object() else {
        return Err(type_error(
            "subscription.subscribe expects a callbacks object",
        ));
    };
    let snapshot = function_property(&callbacks, "snapshot", context)?;
    let update = function_property(&callbacks, "update", context)?;
    let state = HostStateHandle::get(context)?;
    let queued = {
        let mut state = state.0.borrow_mut();
        let Some(PendingOperation::Agents(operation)) =
            state.pending_operations.get_mut(operation_id)
        else {
            return Ok(JsValue::undefined());
        };
        operation.snapshot = snapshot;
        operation.update = update;
        std::mem::take(&mut operation.queued)
    };
    for event in queued {
        dispatch_agent_event(&state, *operation_id, event, context)?;
    }
    Ok(JsValue::undefined())
}

fn function_property(
    object: &JsObject,
    name: &str,
    context: &mut Context,
) -> JsResult<Option<JsFunction>> {
    let value = object.get(JsString::from(name), context)?;
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    let Some(object) = value.as_object() else {
        return Err(type_error(format!(
            "subscription callback {name:?} must be callable"
        )));
    };
    JsFunction::from_object(object)
        .map(Some)
        .ok_or_else(|| type_error(format!("subscription callback {name:?} must be callable")))
}

pub(crate) fn dispatch_agent_event(
    state: &HostStateHandle,
    operation_id: u64,
    event: PluginAgentSubscriptionEvent,
    context: &mut Context,
) -> JsResult<()> {
    let (snapshot, update) = {
        let mut state = state.0.borrow_mut();
        if !state.active {
            return Ok(());
        }
        let Some(PendingOperation::Agents(operation)) =
            state.pending_operations.get_mut(&operation_id)
        else {
            return Ok(());
        };
        if operation.snapshot.is_none() && operation.update.is_none() {
            operation.queued.push(event);
            return Ok(());
        }
        (operation.snapshot.clone(), operation.update.clone())
    };
    match event {
        PluginAgentSubscriptionEvent::Snapshot { agents } => {
            if let Some(snapshot) = snapshot {
                let entries = JsArray::new(context)?;
                for agent in agents {
                    entries.push(agent_entry_value(agent, context)?, context)?;
                }
                let payload = {
                    let mut payload = ObjectInitializer::new(context);
                    payload.property(js_string!("entries"), entries, Attribute::all());
                    payload.build()
                };
                snapshot.call(&JsValue::undefined(), &[payload.into()], context)?;
            }
        }
        PluginAgentSubscriptionEvent::Update {
            update: agent_update,
        } => {
            if let Some(update_callback) = update {
                let payload = agent_update_value(agent_update, context)?;
                let message = {
                    let mut message = ObjectInitializer::new(context);
                    message.property(
                        js_string!("type"),
                        js_string!("agent_update"),
                        Attribute::all(),
                    );
                    message.property(js_string!("payload"), payload, Attribute::all());
                    message.build()
                };
                update_callback.call(&JsValue::undefined(), &[message.into()], context)?;
            }
        }
        PluginAgentSubscriptionEvent::Closed { .. } => {}
    }
    Ok(())
}

fn agent_entry_value(agent: PluginAgent, context: &mut Context) -> JsResult<JsValue> {
    let agent_object = {
        let mut agent_object = ObjectInitializer::new(context);
        agent_object.property(js_string!("id"), JsString::from(agent.id), Attribute::all());
        agent_object.property(
            js_string!("workspaceId"),
            agent.workspace_id.map_or(JsValue::null(), |workspace_id| {
                JsString::from(workspace_id).into()
            }),
            Attribute::all(),
        );
        agent_object.build()
    };
    let mut entry = ObjectInitializer::new(context);
    entry.property(js_string!("agent"), agent_object, Attribute::all());
    Ok(entry.build().into())
}

fn agent_update_value(update: PluginAgentUpdate, context: &mut Context) -> JsResult<JsValue> {
    let (kind, agent_id, agent_object) = match update {
        PluginAgentUpdate::Remove { agent_id } => ("remove", Some(agent_id), None),
        PluginAgentUpdate::Upsert { agent } => {
            let object = {
                let mut object = ObjectInitializer::new(context);
                object.property(js_string!("id"), JsString::from(agent.id), Attribute::all());
                object.property(
                    js_string!("workspaceId"),
                    agent.workspace_id.map_or(JsValue::null(), |workspace_id| {
                        JsString::from(workspace_id).into()
                    }),
                    Attribute::all(),
                );
                object.build()
            };
            ("upsert", None, Some(object))
        }
    };
    let mut payload = ObjectInitializer::new(context);
    payload.property(js_string!("kind"), js_string!(kind), Attribute::all());
    if let Some(agent_id) = agent_id {
        payload.property(
            js_string!("agentId"),
            JsString::from(agent_id),
            Attribute::all(),
        );
    }
    if let Some(agent_object) = agent_object {
        payload.property(js_string!("agent"), agent_object, Attribute::all());
    }
    Ok(payload.build().into())
}

// ---- useWorkspace/useRpc/useMutation/react hooks subset ------------------

fn next_hook(context: &mut Context) -> JsResult<(u64, usize)> {
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    let Some(rendering) = state.rendering.as_mut() else {
        return Err(type_error(
            "hooks may only be called while rendering a plugin component",
        ));
    };
    let index = rendering.hook_cursor;
    rendering.hook_cursor += 1;
    Ok((rendering.instance_id, index))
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

fn use_state(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (instance_id, index) = next_hook(context)?;
    let state = HostStateHandle::get(context)?;
    if let Some(HookSlot::State { value, setter }) = state
        .0
        .borrow()
        .instances
        .get(&instance_id)
        .and_then(|instance| instance.hook_slots.get(index))
    {
        return Ok(JsArray::from_iter([value.clone(), setter.clone().into()], context).into());
    }
    let initial = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let value = match initial.as_callable() {
        Some(init) => init.call(&JsValue::undefined(), &[], context)?,
        None => initial,
    };
    let setter =
        NativeFunction::from_copy_closure_with_captures(set_state, (instance_id, index as u64))
            .to_js_function(context.realm());
    let mut state = state.0.borrow_mut();
    let slots = &mut state
        .instances
        .get_mut(&instance_id)
        .ok_or_else(|| type_error("component instance is unavailable"))?
        .hook_slots;
    let slot = HookSlot::State {
        value: value.clone(),
        setter: setter.clone(),
    };
    if slots.len() == index {
        slots.push(slot);
    } else {
        slots[index] = slot;
    }
    Ok(JsArray::from_iter([value, setter.into()], context).into())
}

fn set_state(
    _this: &JsValue,
    args: &[JsValue],
    (instance_id, index): &(u64, u64),
    context: &mut Context,
) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let update = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let next = if let Some(updater) = update.as_callable() {
        let current = {
            let state = state.0.borrow();
            let Some(HookSlot::State { value, .. }) = state
                .instances
                .get(instance_id)
                .and_then(|instance| instance.hook_slots.get(*index as usize))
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
    if let Some(instance) = state.instances.get_mut(instance_id)
        && let Some(HookSlot::State { value, .. }) = instance.hook_slots.get_mut(*index as usize)
        && !JsValue::same_value(value, &next)
    {
        *value = next;
        state.dirty_instances.insert(*instance_id);
    }
    Ok(JsValue::undefined())
}

fn use_memo(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let factory = args
        .first()
        .and_then(|value| value.as_object())
        .and_then(JsFunction::from_object)
        .ok_or_else(|| type_error("useMemo requires a factory function"))?;
    let deps = deps_from_value(args.get(1), context)?;
    let (instance_id, index) = next_hook(context)?;
    let cached = {
        let state = HostStateHandle::get(context)?;
        let state = state.0.borrow();
        state.instances.get(&instance_id).and_then(|instance| {
            match instance.hook_slots.get(index) {
                Some(HookSlot::Memo { value, deps: old }) if deps_equal(old, &deps) => {
                    Some(value.clone())
                }
                _ => None,
            }
        })
    };
    if let Some(cached) = cached {
        return Ok(cached);
    }
    let value = factory.call(&JsValue::undefined(), &[], context)?;
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    let instance = state
        .instances
        .get_mut(&instance_id)
        .ok_or_else(|| type_error("component instance is unavailable"))?;
    if instance.hook_slots.len() == index {
        instance.hook_slots.push(HookSlot::Memo {
            value: value.clone(),
            deps,
        });
    } else {
        instance.hook_slots[index] = HookSlot::Memo {
            value: value.clone(),
            deps,
        };
    }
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
    let (instance_id, index) = next_hook(context)?;
    let cached = {
        let state = HostStateHandle::get(context)?;
        let state = state.0.borrow();
        state.instances.get(&instance_id).and_then(|instance| {
            match instance.hook_slots.get(index) {
                Some(HookSlot::Callback { value, deps: old }) if deps_equal(old, &deps) => {
                    Some(value.clone())
                }
                _ => None,
            }
        })
    };
    if let Some(cached) = cached {
        return Ok(cached);
    }
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    let instance = state
        .instances
        .get_mut(&instance_id)
        .ok_or_else(|| type_error("component instance is unavailable"))?;
    if instance.hook_slots.len() == index {
        instance.hook_slots.push(HookSlot::Callback {
            value: callback.clone(),
            deps,
        });
    } else {
        instance.hook_slots[index] = HookSlot::Callback {
            value: callback.clone(),
            deps,
        };
    }
    Ok(callback)
}

fn use_workspace(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let workspace_id = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let selector = args
        .get(1)
        .and_then(|value| value.as_object())
        .and_then(JsFunction::from_object);
    let (instance_id, index) = next_hook(context)?;
    let input = {
        let state = HostStateHandle::get(context)?;
        let state = state.0.borrow();
        state
            .rendering
            .as_ref()
            .map(|rendering| rendering.input.clone())
            .ok_or_else(|| type_error("useWorkspace requires an active render"))?
    };
    let requested_workspace_id = if workspace_id.is_undefined() || workspace_id.is_null() {
        None
    } else {
        Some(
            workspace_id
                .as_string()
                .map(|value| value.to_std_string_escaped())
                .ok_or_else(|| type_error("useWorkspace workspace id must be a string"))?,
        )
    };
    let matches_workspace = requested_workspace_id
        .as_deref()
        .is_none_or(|workspace_id| workspace_id == input.workspace_id.as_str());
    let selected = if input.workspace_id.is_empty() || !matches_workspace {
        JsValue::null()
    } else {
        let mut workspace = ObjectInitializer::new(context);
        workspace.property(
            js_string!("id"),
            JsString::from(input.workspace_id.as_str()),
            Attribute::all(),
        );
        workspace.property(
            js_string!("name"),
            JsString::from(input.workspace_name.as_str()),
            Attribute::all(),
        );
        let workspace: JsValue = workspace.build().into();
        if let Some(selector) = selector {
            selector.call(&JsValue::undefined(), &[workspace], context)?
        } else {
            workspace
        }
    };
    let state = HostStateHandle::get(context)?;
    let previous = {
        let state = state.0.borrow();
        let Some(instance) = state.instances.get(&instance_id) else {
            return Err(type_error("component instance is unavailable"));
        };
        match instance.hook_slots.get(index) {
            Some(HookSlot::Workspace { value: old }) => Some(old.clone()),
            _ => None,
        }
    };
    let reused = match previous {
        Some(old) if shallow_equal(&old, &selected, context)? => Some(old),
        _ => None,
    };
    if let Some(reused) = reused {
        return Ok(reused);
    }
    let mut state = state.0.borrow_mut();
    let instance = state
        .instances
        .get_mut(&instance_id)
        .ok_or_else(|| type_error("component instance is unavailable"))?;
    if instance.hook_slots.len() == index {
        instance.hook_slots.push(HookSlot::Workspace {
            value: selected.clone(),
        });
    } else {
        instance.hook_slots[index] = HookSlot::Workspace {
            value: selected.clone(),
        };
    }
    Ok(selected)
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
    Ok(
        NativeFunction::from_copy_closure_with_captures(call_rpc_contract, (contract,))
            .to_js_function(context.realm())
            .into(),
    )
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

fn use_mutation(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let options = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let Some(options) = options.as_object() else {
        return Err(type_error("useMutation expects an options object"));
    };
    let mutation_fn = extract_function(&options, "mutationFn", context)?;
    let (instance_id, index) = next_hook(context)?;
    let state = HostStateHandle::get(context)?;
    let ensure = {
        let state = state.0.borrow();
        !matches!(
            state
                .instances
                .get(&instance_id)
                .and_then(|i| i.hook_slots.get(index)),
            Some(HookSlot::Mutation(_))
        )
    };
    if ensure {
        let mutate = NativeFunction::from_copy_closure_with_captures(
            mutation_mutate,
            (instance_id, index as u64),
        )
        .to_js_function(context.realm());
        let mut state = state.0.borrow_mut();
        let instance = state
            .instances
            .get_mut(&instance_id)
            .ok_or_else(|| type_error("component instance is unavailable"))?;
        let slot = MutationSlot {
            data: JsValue::undefined(),
            error: JsValue::null(),
            is_pending: false,
            generation: 0,
            mutation_fn: mutation_fn.clone(),
            mutate,
        };
        if instance.hook_slots.len() == index {
            instance.hook_slots.push(HookSlot::Mutation(slot));
        } else {
            instance.hook_slots[index] = HookSlot::Mutation(slot);
        }
    } else {
        let mut state = state.0.borrow_mut();
        if let Some(instance) = state.instances.get_mut(&instance_id)
            && let Some(HookSlot::Mutation(slot)) = instance.hook_slots.get_mut(index)
        {
            slot.mutation_fn = mutation_fn;
        }
    }

    let getters = [("data", 0u8), ("error", 1u8), ("isPending", 2u8)].map(|(name, field)| {
        (
            name,
            NativeFunction::from_copy_closure_with_captures(
                mutation_getter,
                (instance_id, index as u64, field),
            )
            .to_js_function(context.realm()),
        )
    });
    let mutate = {
        let state = state.0.borrow();
        let Some(instance) = state.instances.get(&instance_id) else {
            return Err(type_error("component instance is unavailable"));
        };
        let Some(HookSlot::Mutation(slot)) = instance.hook_slots.get(index) else {
            return Err(type_error("mutation hook order changed"));
        };
        slot.mutate.clone()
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
    Ok(result.build().into())
}

fn mutation_getter(
    _this: &JsValue,
    _args: &[JsValue],
    (instance_id, index, field): &(u64, u64, u8),
    context: &mut Context,
) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let state = state.0.borrow();
    let Some(instance) = state.instances.get(instance_id) else {
        return Ok(JsValue::undefined());
    };
    let Some(HookSlot::Mutation(slot)) = instance.hook_slots.get(*index as usize) else {
        return Ok(JsValue::undefined());
    };
    Ok(match field {
        0 => slot.data.clone(),
        1 => slot.error.clone(),
        _ => slot.is_pending.into(),
    })
}

fn mutation_mutate(
    _this: &JsValue,
    args: &[JsValue],
    (instance_id, index): &(u64, u64),
    context: &mut Context,
) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let (mutation_fn, generation) = {
        let mut state = state.0.borrow_mut();
        let mutation = {
            let Some(instance) = state.instances.get_mut(instance_id) else {
                return Err(type_error("component instance is unavailable"));
            };
            let Some(HookSlot::Mutation(slot)) = instance.hook_slots.get_mut(*index as usize)
            else {
                return Err(type_error("mutation hook is unavailable"));
            };
            slot.generation += 1;
            slot.is_pending = true;
            slot.error = JsValue::null();
            (slot.mutation_fn.clone(), slot.generation)
        };
        state.dirty_instances.insert(*instance_id);
        mutation
    };
    let input = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let result = match mutation_fn.call(&JsValue::undefined(), &[input], context) {
        Ok(result) => result,
        Err(error) => {
            let opaque = error.into_opaque(context)?;
            mutation_rejected(
                &JsValue::undefined(),
                &[opaque],
                &(*instance_id, *index, generation),
                context,
            )?;
            return Ok(JsValue::undefined());
        }
    };
    let Some(object) = result.as_object() else {
        mutation_resolved(
            &JsValue::undefined(),
            &[result],
            &(*instance_id, *index, generation),
            context,
        )?;
        return Ok(JsValue::undefined());
    };
    let Ok(promise) = JsPromise::from_object(object) else {
        mutation_resolved(
            &JsValue::undefined(),
            &[result],
            &(*instance_id, *index, generation),
            context,
        )?;
        return Ok(JsValue::undefined());
    };
    let resolved = NativeFunction::from_copy_closure_with_captures(
        mutation_resolved,
        (*instance_id, *index, generation),
    )
    .to_js_function(context.realm());
    let rejected = NativeFunction::from_copy_closure_with_captures(
        mutation_rejected,
        (*instance_id, *index, generation),
    )
    .to_js_function(context.realm());
    promise.then(Some(resolved), Some(rejected), context)?;
    Ok(JsValue::undefined())
}

fn mutation_resolved(
    _this: &JsValue,
    args: &[JsValue],
    (instance_id, index, generation): &(u64, u64, u64),
    context: &mut Context,
) -> JsResult<JsValue> {
    let value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    let updated = if let Some(instance) = state.instances.get_mut(instance_id)
        && let Some(HookSlot::Mutation(slot)) = instance.hook_slots.get_mut(*index as usize)
        && slot.generation == *generation
    {
        slot.data = value;
        slot.error = JsValue::null();
        slot.is_pending = false;
        true
    } else {
        false
    };
    if updated {
        state.dirty_instances.insert(*instance_id);
    }
    Ok(JsValue::undefined())
}

fn mutation_rejected(
    _this: &JsValue,
    args: &[JsValue],
    (instance_id, index, generation): &(u64, u64, u64),
    context: &mut Context,
) -> JsResult<JsValue> {
    let value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    let updated = if let Some(instance) = state.instances.get_mut(instance_id)
        && let Some(HookSlot::Mutation(slot)) = instance.hook_slots.get_mut(*index as usize)
        && slot.generation == *generation
    {
        slot.error = value;
        slot.is_pending = false;
        true
    } else {
        false
    };
    if updated {
        state.dirty_instances.insert(*instance_id);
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

fn emit_console(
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

enum SubscriptionObserver {
    Hook(u64, usize),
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
    host.subscribe_rpc(
        RpcInvocation {
            operation_id,
            method,
            input,
        },
        events,
    );
    Ok(())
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
    let (id, index) = next_hook(context)?;
    let state = HostStateHandle::get(context)?;
    let previous = state
        .0
        .borrow()
        .instances
        .get(&id)
        .and_then(|i| i.hook_slots.get(index))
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
            SubscriptionObserver::Hook(id, index),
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
    let mut state = state.0.borrow_mut();
    let slots = &mut state
        .instances
        .get_mut(&id)
        .ok_or_else(|| type_error("component instance is unavailable"))?
        .hook_slots;
    if slots.len() == index {
        slots.push(HookSlot::Subscription(slot));
    } else {
        slots[index] = HookSlot::Subscription(slot);
    }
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
        let signal = options
            .get(js_string!("signal"), context)?
            .as_object()
            .and_then(|object| object.downcast_ref::<AbortSignalData>().map(|s| s.id));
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
    let release = |as_promise| {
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
    let handle = release(false);
    let release = release(true);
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
        SubscriptionObserver::Hook(id, index) => {
            let status = if error.is_some() {
                "error"
            } else if closed {
                "closed"
            } else {
                "live"
            };
            let mut data = state.0.borrow_mut();
            let Some(HookSlot::Subscription(slot)) = data
                .instances
                .get_mut(id)
                .and_then(|instance| instance.hook_slots.get_mut(*index))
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
