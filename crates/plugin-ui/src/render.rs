use crate::host::{
    HostStateHandle, pop_component_scope, pop_context_value, push_component_scope,
    push_context_value, type_error,
};
use crate::press;
use crate::types::{
    ConsoleStream, HostComponentKind, NeutralNode, PluginIcon, PluginUiEvent,
    SETTINGS_SECTION_TRAILING_KEY, emit_event,
};
use boa_engine::object::JsObject;
use boa_engine::object::ObjectInitializer;
use boa_engine::object::builtins::{JsArray, JsFunction};
use boa_engine::property::PropertyKey;
use boa_engine::{Context, JsError, JsValue, js_string};
use serde_json::Value;
use std::collections::BTreeMap;

const MAX_TREE_DEPTH: usize = 128;

pub(crate) fn neutralize_root(
    value: JsValue,
    instance_id: u64,
    context: &mut Context,
    event_handlers: &mut BTreeMap<u64, JsFunction>,
) -> Result<NeutralNode, JsError> {
    let mut children = Vec::new();
    neutralize_child(
        value,
        instance_id,
        context,
        &mut children,
        0,
        "",
        event_handlers,
    )?;
    Ok(match children.len() {
        0 => NeutralNode::Empty,
        1 => children.remove(0),
        _ => NeutralNode::Element {
            component: HostComponentKind::View,
            key: None,
            props: BTreeMap::new(),
            style: BTreeMap::new(),
            accessibility_role: None,
            accessibility_label: None,
            events: BTreeMap::new(),
            children,
        },
    })
}

fn child_path(parent: &str, index: usize) -> String {
    if parent.is_empty() {
        format!("{index}")
    } else {
        format!("{parent}/{index}")
    }
}

fn element_key(object: &JsObject, context: &mut Context) -> Result<Option<String>, JsError> {
    let key = object.get(js_string!("key"), context)?;
    Ok(key.as_string().map(|key| key.to_std_string_escaped()))
}

/// The items of an array of children with their paths. A keyed item keeps its path, and with it
/// its hooks, wherever it moves in the array.
fn array_items(
    array: &JsObject,
    path: &str,
    context: &mut Context,
) -> Result<Vec<(JsValue, String)>, JsError> {
    let length = array
        .get(js_string!("length"), context)?
        .to_length(context)?;
    let mut items = Vec::new();
    let mut seen = BTreeMap::<String, usize>::new();
    for index in 0..length {
        let item = array.get(index, context)?;
        let key = match item.as_object() {
            Some(object) if !object.is_array() => element_key(&object, context)?,
            _ => None,
        };
        if let Some(key) = &key {
            *seen.entry(key.clone()).or_default() += 1;
        }
        items.push((item, key));
    }
    Ok(items
        .into_iter()
        .enumerate()
        .map(|(index, (item, key))| {
            let path = match key.filter(|key| seen[key] == 1) {
                Some(key) => format!("{path}/{key:?}"),
                None => child_path(path, index),
            };
            (item, path)
        })
        .collect())
}

fn neutralize_child(
    value: JsValue,
    instance_id: u64,
    context: &mut Context,
    output: &mut Vec<NeutralNode>,
    depth: usize,
    path: &str,
    event_handlers: &mut BTreeMap<u64, JsFunction>,
) -> Result<(), JsError> {
    if depth >= MAX_TREE_DEPTH {
        return Err(type_error(
            "plugin UI tree exceeded the neutral depth limit",
        ));
    }
    if value.is_undefined() || value.is_null() {
        return Ok(());
    }
    if let Some(boolean) = value.as_boolean() {
        if !boolean {
            return Ok(());
        }
        output.push(NeutralNode::Text {
            text: boolean.to_string(),
        });
        return Ok(());
    }
    if let Some(string) = value.as_string() {
        output.push(NeutralNode::Text {
            text: string.to_std_string_escaped(),
        });
        return Ok(());
    }
    if let Some(number) = value.as_number() {
        output.push(NeutralNode::Text {
            text: number.to_string(),
        });
        return Ok(());
    }
    let Some(object) = value.as_object() else {
        return Ok(());
    };
    if object.is_array() {
        for (item, path) in array_items(&object, path, context)? {
            neutralize_child(
                item,
                instance_id,
                context,
                output,
                depth + 1,
                &path,
                event_handlers,
            )?;
        }
        return Ok(());
    }
    let start = output.len();
    neutralize_object(
        &object,
        instance_id,
        context,
        output,
        depth,
        path,
        event_handlers,
    )?;
    // A component's key tells its element from its siblings.
    if let [NeutralNode::Element { key, .. }] = &mut output[start..]
        && let Some(outer) = element_key(&object, context)?
    {
        *key = Some(outer);
    }
    Ok(())
}

fn neutralize_object(
    object: &JsObject,
    instance_id: u64,
    context: &mut Context,
    output: &mut Vec<NeutralNode>,
    depth: usize,
    path: &str,
    event_handlers: &mut BTreeMap<u64, JsFunction>,
) -> Result<(), JsError> {
    let type_value = object.get(js_string!("type"), context)?;
    let props_value = object.get(js_string!("props"), context)?;
    if type_value
        .as_symbol()
        .and_then(|symbol| symbol.description())
        == Some(js_string!("Paseo JSX Fragment"))
    {
        neutralize_children_value(
            props_value
                .as_object()
                .and_then(|props| props.get(js_string!("children"), context).ok())
                .unwrap_or_else(JsValue::undefined),
            instance_id,
            context,
            output,
            depth + 1,
            path,
            event_handlers,
        )?;
        return Ok(());
    }
    if type_value.is_string() {
        output.push(neutralize_element(
            object,
            type_value,
            instance_id,
            context,
            depth + 1,
            path,
            event_handlers,
        )?);
        return Ok(());
    }
    if let Some(type_object) = type_value.as_object() {
        let marker = type_object
            .get(js_string!("$$typeof"), context)
            .ok()
            .and_then(|value| value.as_string().map(|s| s.to_std_string_escaped()));
        if marker.as_deref() == Some("paseo.context.provider") {
            let context_id = type_object
                .get(js_string!("_contextId"), context)?
                .as_number()
                .map(|value| value as u64)
                .ok_or_else(|| type_error("context provider is missing its context ID"))?;
            let props_object = props_value
                .as_object()
                .unwrap_or_else(|| JsObject::with_object_proto(context.intrinsics()));
            let value = props_object.get(js_string!("value"), context)?;
            push_context_value(context_id, value, context)?;
            let children = props_object.get(js_string!("children"), context)?;
            let result = neutralize_children_value(
                children,
                instance_id,
                context,
                output,
                depth + 1,
                path,
                event_handlers,
            );
            pop_context_value(context);
            result?;
            return Ok(());
        }
        let callable = match marker.as_deref() {
            Some("paseo.react.memo") => type_object
                .get(js_string!("type"), context)?
                .as_object()
                .and_then(JsFunction::from_object),
            Some("paseo.react.forwardRef") => type_object
                .get(js_string!("render"), context)?
                .as_object()
                .and_then(JsFunction::from_object),
            _ => JsFunction::from_object(type_object.clone()),
        };
        if let Some(callable) = callable {
            let is_forward_ref = marker.as_deref() == Some("paseo.react.forwardRef");
            let props = props_value
                .as_object()
                .map(JsValue::from)
                .unwrap_or_else(|| JsObject::with_object_proto(context.intrinsics()).into());
            // A component that returns another component keeps the same path: nest the scope, or
            // the two would share one list of hooks.
            let path = &format!("{path}>");
            let previous = push_component_scope(path.clone(), context)?;
            let args = if is_forward_ref {
                let ref_value = props
                    .as_object()
                    .and_then(|object| object.get(js_string!("ref"), context).ok())
                    .unwrap_or_else(JsValue::undefined);
                vec![props.clone(), ref_value]
            } else {
                vec![props]
            };
            let result = callable.call(&JsValue::undefined(), &args, context);
            pop_component_scope(previous, context);
            let rendered = result?;
            neutralize_child(
                rendered,
                instance_id,
                context,
                output,
                depth + 1,
                path,
                event_handlers,
            )?;
            return Ok(());
        }
        return Err(type_error(
            "unsupported component type in plugin UI: expected a host or function component",
        ));
    }
    if type_value.as_callable().is_some() {
        // Callable values that are not objects are unusual, but treat them as components.
        let props = props_value
            .as_object()
            .map(JsValue::from)
            .unwrap_or_else(|| JsObject::with_object_proto(context.intrinsics()).into());
        let path = &format!("{path}>");
        let previous = push_component_scope(path.clone(), context)?;
        let result =
            type_value
                .as_callable()
                .unwrap()
                .call(&JsValue::undefined(), &[props], context);
        pop_component_scope(previous, context);
        neutralize_child(
            result?,
            instance_id,
            context,
            output,
            depth + 1,
            path,
            event_handlers,
        )?;
        return Ok(());
    }
    Err(type_error(
        "unsupported component type in plugin UI: expected a host or function component",
    ))
}

fn neutralize_children_value(
    value: JsValue,
    instance_id: u64,
    context: &mut Context,
    output: &mut Vec<NeutralNode>,
    depth: usize,
    path: &str,
    event_handlers: &mut BTreeMap<u64, JsFunction>,
) -> Result<(), JsError> {
    if let Some(object) = value.as_object()
        && object.is_array()
    {
        for (item, path) in array_items(&object, path, context)? {
            neutralize_child(
                item,
                instance_id,
                context,
                output,
                depth,
                &path,
                event_handlers,
            )?;
        }
        return Ok(());
    }
    neutralize_child(
        value,
        instance_id,
        context,
        output,
        depth,
        &child_path(path, 0),
        event_handlers,
    )
}

fn host_component_kind(name: &str) -> Option<HostComponentKind> {
    Some(match name {
        "View"
        | "ScrollView"
        | "SafeAreaView"
        | "KeyboardAvoidingView"
        | "Image"
        | "FlatList"
        | "Animated.View"
        | "StatusBar"
        | "RefreshControl" => HostComponentKind::View,
        "Text" | "ActivityIndicator" | "Animated.Text" | "StreamedText" | "Loading" => {
            HostComponentKind::Text
        }
        "Shortcut" => HostComponentKind::Shortcut,
        "DocumentFrame" => HostComponentKind::DocumentFrame,
        "HtmlFrame" => HostComponentKind::HtmlFrame,
        "AgentChat" => HostComponentKind::AgentChat,
        "Pressable" | "TouchableOpacity" | "TouchableHighlight" => HostComponentKind::Pressable,
        "TextInput" | "SettingsInput" => HostComponentKind::TextInput,
        "Switch" | "SettingsSwitch" => HostComponentKind::SettingsSwitch,
        "Modal" => HostComponentKind::Modal,
        "Markdown" => HostComponentKind::Markdown,
        "SidebarRow" => HostComponentKind::SidebarRow,
        // Drawn by `sidebar_separator`.
        "SidebarSeparator" => HostComponentKind::View,
        "SidebarFooterIcon" => HostComponentKind::SidebarFooterIcon,
        "ExternalLink" => HostComponentKind::ExternalLink,
        "SettingsSection" | "SettingsGroup" => HostComponentKind::SettingsSection,
        "SettingsCard" => HostComponentKind::SettingsCard,
        "SettingsRow" => HostComponentKind::SettingsRow,
        "SettingsSelect" => HostComponentKind::SettingsSelect,
        "SettingsAction" => HostComponentKind::SettingsAction,
        "ProviderIcon" => HostComponentKind::ProviderIcon,
        "ProjectIcon" => HostComponentKind::ProjectIcon,
        "Icon" => HostComponentKind::Icon,
        "ComposerPill" => HostComponentKind::ComposerPill,
        "ComposerControl" => HostComponentKind::ComposerControl,
        "WorkspaceRowBadge" => HostComponentKind::WorkspaceRowBadge,
        _ => return None,
    })
}

/// Fills its parent, as upstream's embed does. `composer` is left out for a chat without one.
fn neutralize_agent_chat(
    source: &JsObject,
    key: Option<String>,
    context: &mut Context,
) -> Result<NeutralNode, JsError> {
    let text = |source: &JsObject, name: &str, context: &mut Context| {
        let value = source.get(boa_engine::JsString::from(name), context)?;
        Ok::<_, JsError>(value.as_string().map(|value| value.to_std_string_escaped()))
    };
    let mut props = BTreeMap::new();
    for name in ["agentId", "hostId"] {
        if let Some(value) = text(source, name, context)? {
            props.insert(name.to_owned(), Value::String(value));
        }
    }
    let composer = source.get(js_string!("composer"), context)?;
    if composer.as_boolean() != Some(false) {
        let mut options = serde_json::Map::new();
        if let Some(composer) = composer.as_object() {
            for name in ["controls", "placeholder"] {
                if let Some(value) = text(&composer, name, context)? {
                    options.insert(name.to_owned(), Value::String(value));
                }
            }
        }
        props.insert("composer".to_owned(), Value::Object(options));
    }
    Ok(NeutralNode::Element {
        component: HostComponentKind::AgentChat,
        key,
        props,
        style: BTreeMap::from([
            ("flex".to_owned(), 1.into()),
            ("minHeight".to_owned(), 0.into()),
        ]),
        accessibility_role: None,
        accessibility_label: None,
        events: BTreeMap::new(),
        children: Vec::new(),
    })
}

/// A badge with neither glyph nor label draws nothing; an invalid icon fails the whole item.
fn neutralize_row_badge(
    source: &JsObject,
    key: Option<String>,
    instance_id: u64,
    context: &mut Context,
) -> Result<NeutralNode, JsError> {
    let text = |name: &str, context: &mut Context| -> Result<Option<String>, JsError> {
        Ok(source
            .get(boa_engine::JsString::from(name), context)?
            .as_string()
            .map(|value| value.to_std_string_escaped()))
    };
    let mut props = BTreeMap::new();
    if let Some(icon) = crate::host::parse_component_icon(source, context)? {
        props.insert("icon".to_owned(), serde_json::json!(icon));
    }
    let label = text("label", context)?.filter(|label| !label.is_empty());
    if let Some(label) = &label {
        props.insert("label".to_owned(), Value::String(label.clone()));
    }
    if props.is_empty() {
        return Ok(NeutralNode::Empty);
    }
    if let Some(tone) = text("tone", context)? {
        props.insert("tone".to_owned(), Value::String(tone));
    }
    let accessibility_label = text("accessibilityLabel", context)?.or(label).or_else(|| {
        let handle = HostStateHandle::get(context).ok()?;
        let state = handle.0.borrow();
        let registration = state.instances.get(&instance_id)?.registration_id;
        let item = state.workspace_row_badge_items.get(&registration)?;
        Some(item.metadata.title.clone())
    });
    Ok(NeutralNode::Element {
        component: HostComponentKind::WorkspaceRowBadge,
        key,
        props,
        style: BTreeMap::new(),
        accessibility_role: None,
        accessibility_label,
        events: BTreeMap::new(),
        children: Vec::new(),
    })
}

/// Puts a declared `icon` into `props`; one that is a component becomes the returned children.
#[allow(clippy::too_many_arguments)]
fn component_icon(
    source: &JsObject,
    props: &mut BTreeMap<String, Value>,
    size: i32,
    instance_id: u64,
    context: &mut Context,
    depth: usize,
    path: &str,
    event_handlers: &mut BTreeMap<u64, JsFunction>,
) -> Result<Vec<NeutralNode>, JsError> {
    let mut children = Vec::new();
    if let Some(icon) = crate::host::parse_component_icon(source, context)? {
        props.insert("icon".to_owned(), serde_json::json!(icon));
    } else {
        let icon = source.get(js_string!("icon"), context)?;
        if crate::host::component_function(&icon, context)?.is_some() {
            let color = {
                let handle = HostStateHandle::get(context)?;
                let state = handle.0.borrow();
                state
                    .instances
                    .get(&instance_id)
                    .and_then(|instance| instance.input.theme.colors.get("foregroundMuted"))
                    .cloned()
                    .unwrap_or_default()
            };
            let attribute = boa_engine::property::Attribute::all();
            let icon_props = ObjectInitializer::new(context)
                .property(js_string!("size"), size, attribute)
                .property(
                    js_string!("color"),
                    boa_engine::JsString::from(color),
                    attribute,
                )
                .build();
            let element = ObjectInitializer::new(context)
                .property(js_string!("type"), icon, attribute)
                .property(js_string!("props"), icon_props, attribute)
                .build();
            neutralize_child(
                element.into(),
                instance_id,
                context,
                &mut children,
                depth,
                &child_path(path, 0),
                event_handlers,
            )?;
        }
    }
    Ok(children)
}

/// Upstream `SidebarSeparator`: the line between the rows of an item, edge to edge in the footer.
fn sidebar_separator(
    key: Option<String>,
    instance_id: u64,
    context: &mut Context,
) -> Result<NeutralNode, JsError> {
    let footer = sidebar_footer_item(instance_id, context)?;
    if footer.as_ref().is_some_and(|item| item.icon) {
        let message = "SidebarSeparator cannot render inside addSidebarFooterIcon";
        return Err(boa_engine::JsNativeError::error()
            .with_message(message)
            .into());
    }
    let handle = HostStateHandle::get(context)?;
    let state = handle.0.borrow();
    let instance = state.instances.get(&instance_id);
    let color = instance.and_then(|own| own.input.theme.colors.get("border").cloned());
    let (across, along) = if footer.is_some() { (-8, 2) } else { (0, 4) };
    Ok(NeutralNode::Element {
        component: HostComponentKind::View,
        key,
        props: BTreeMap::new(),
        style: BTreeMap::from([
            ("height".to_owned(), 1.into()),
            ("backgroundColor".to_owned(), color.into()),
            ("marginHorizontal".to_owned(), across.into()),
            ("marginVertical".to_owned(), along.into()),
        ]),
        accessibility_role: None,
        accessibility_label: None,
        events: BTreeMap::new(),
        children: Vec::new(),
    })
}

/// Upstream `SidebarFooterIcon`: one button on the footer's icon line.
fn neutralize_footer_icon(
    source: &JsObject,
    key: Option<String>,
    instance_id: u64,
    context: &mut Context,
    depth: usize,
    path: &str,
    event_handlers: &mut BTreeMap<u64, JsFunction>,
) -> Result<NeutralNode, JsError> {
    fn text(
        source: &JsObject,
        name: &str,
        context: &mut Context,
    ) -> Result<Option<String>, JsError> {
        Ok(source
            .get(boa_engine::JsString::from(name), context)?
            .as_string()
            .map(|value| value.to_std_string_escaped()))
    }
    let title = sidebar_footer_item(instance_id, context)?
        .filter(|item| item.icon)
        .ok_or_else(|| {
            boa_engine::JsNativeError::error()
                .with_message("SidebarFooterIcon must render inside addSidebarFooterIcon")
        })?
        .title;
    let label = text(source, "label", context)?
        .map(|label| label.trim().to_owned())
        .filter(|label| !label.is_empty())
        .unwrap_or(title);
    let active = source.get(js_string!("active"), context)?.to_boolean();
    let mut props = BTreeMap::from([
        ("label".to_owned(), Value::String(label.clone())),
        ("active".to_owned(), Value::Bool(active)),
    ]);
    let mut spoken = String::new();
    if let Some(badge) = source.get(js_string!("badge"), context)?.as_object()
        && let Some(value) = text(&badge, "text", context)?.filter(|value| !value.trim().is_empty())
    {
        spoken = text(&badge, "accessibilityLabel", context)?
            .unwrap_or_else(|| value.clone())
            .trim()
            .to_owned();
        props.insert("badge".to_owned(), Value::String(value));
        let tone = text(&badge, "tone", context)?.unwrap_or_else(|| "accent".to_owned());
        props.insert("badgeTone".to_owned(), Value::String(tone));
    }
    let children = component_icon(
        source,
        &mut props,
        16,
        instance_id,
        context,
        depth,
        path,
        event_handlers,
    )?;
    let mut events = BTreeMap::new();
    if let Some(press) = source
        .get(js_string!("onPress"), context)?
        .as_object()
        .and_then(JsFunction::from_object)
    {
        let id = register_event_handler(instance_id, press, context, event_handlers)?;
        events.insert("onPress".to_owned(), id);
    }
    Ok(NeutralNode::Element {
        component: HostComponentKind::SidebarFooterIcon,
        key,
        props,
        style: BTreeMap::new(),
        accessibility_role: None,
        accessibility_label: Some(if spoken.is_empty() {
            label
        } else {
            format!("{label}, {spoken}")
        }),
        events,
        children,
    })
}

fn sidebar_footer_item(
    instance_id: u64,
    context: &mut Context,
) -> Result<Option<crate::PluginSidebarFooterItem>, JsError> {
    let handle = HostStateHandle::get(context)?;
    let state = handle.0.borrow();
    Ok(state
        .instances
        .get(&instance_id)
        .and_then(|instance| state.sidebar_footer_items.get(&instance.registration_id))
        .map(|item| item.metadata.clone()))
}

/// A pill's text, state and press. A component icon is drawn into its only child.
fn neutralize_composer_pill(
    source: &JsObject,
    key: Option<String>,
    instance_id: u64,
    context: &mut Context,
    depth: usize,
    path: &str,
    event_handlers: &mut BTreeMap<u64, JsFunction>,
) -> Result<NeutralNode, JsError> {
    let mut text = |name: &str| -> Result<Option<String>, JsError> {
        Ok(source
            .get(boa_engine::JsString::from(name), context)?
            .as_string()
            .map(|value| value.to_std_string_escaped()))
    };
    let label = text("label")?.unwrap_or_default();
    let title = text("title")?
        .map(|title| title.trim().to_owned())
        .filter(|title| !title.is_empty());
    let mut props = BTreeMap::from([("label".to_owned(), Value::String(label.clone()))]);
    if let Some(title) = &title {
        props.insert("title".to_owned(), Value::String(title.clone()));
    }
    for name in ["disabled", "pending"] {
        let on = source
            .get(boa_engine::JsString::from(name), context)?
            .to_boolean();
        props.insert(name.to_owned(), Value::Bool(on));
    }
    let children = component_icon(
        source,
        &mut props,
        14,
        instance_id,
        context,
        depth,
        path,
        event_handlers,
    )?;
    let mut events = BTreeMap::new();
    if let Some(press) = source
        .get(js_string!("onPress"), context)?
        .as_object()
        .and_then(JsFunction::from_object)
    {
        let id = register_event_handler(instance_id, press, context, event_handlers)?;
        events.insert("onPress".to_owned(), id);
    }
    let accessibility_label = title
        .or_else(|| Some(label.trim().to_owned()).filter(|label| !label.is_empty()))
        .or_else(|| {
            let handle = HostStateHandle::get(context).ok()?;
            let state = handle.0.borrow();
            let registration = state.instances.get(&instance_id)?.registration_id;
            let item = state.composer_pill_items.get(&registration)?;
            Some(item.metadata.title.clone())
        });
    Ok(NeutralNode::Element {
        component: HostComponentKind::ComposerPill,
        key,
        props,
        style: BTreeMap::new(),
        accessibility_role: None,
        accessibility_label,
        events,
        children,
    })
}

/// What `composer.js` says of a `Toggle`, `Select`, `Combobox` or `Action`.
fn neutralize_composer_control(
    source: &JsObject,
    key: Option<String>,
    instance_id: u64,
    context: &mut Context,
    depth: usize,
    path: &str,
    event_handlers: &mut BTreeMap<u64, JsFunction>,
) -> Result<NeutralNode, JsError> {
    let mut props = BTreeMap::new();
    let children = component_icon(
        source,
        &mut props,
        16,
        instance_id,
        context,
        depth,
        path,
        event_handlers,
    )?;
    let mut events = BTreeMap::new();
    for name in source.own_property_keys(context)? {
        let value = source.get(name.clone(), context)?;
        let name = name.to_string();
        if name == "icon" {
            continue;
        }
        if let Some(handler) = value.as_function() {
            let id = register_event_handler(instance_id, handler, context, event_handlers)?;
            events.insert(name, id);
        } else if let Some(value) = json_property_value(&value, context)? {
            props.insert(name, value);
        }
    }
    let title = props.get("title").and_then(Value::as_str);
    Ok(NeutralNode::Element {
        component: HostComponentKind::ComposerControl,
        key,
        accessibility_label: title.map(str::to_owned),
        props,
        style: BTreeMap::new(),
        accessibility_role: None,
        events,
        children,
    })
}

fn neutralize_element(
    object: &JsObject,
    type_value: JsValue,
    instance_id: u64,
    context: &mut Context,
    depth: usize,
    path: &str,
    event_handlers: &mut BTreeMap<u64, JsFunction>,
) -> Result<NeutralNode, JsError> {
    let Some(type_name) = type_value.as_string() else {
        return Err(type_error(
            "unsupported component type in plugin UI: expected a host component",
        ));
    };
    let type_name = type_name.to_std_string_escaped();
    let Some(component) = host_component_kind(&type_name) else {
        return Err(type_error(format!(
            "unsupported host component {type_name:?} in plugin UI"
        )));
    };
    let key = element_key(object, context)?;
    let props_value = object.get(js_string!("props"), context)?;
    let props_object = props_value
        .as_object()
        .unwrap_or_else(|| JsObject::with_object_proto(context.intrinsics()));
    let mut props = BTreeMap::new();
    if type_name == "SidebarSeparator" {
        return sidebar_separator(key, instance_id, context);
    }
    if component == HostComponentKind::DocumentFrame {
        let url = props_object.get(js_string!("url"), context)?;
        let url = url.as_string().map(|url| url.to_std_string_escaped());
        // As upstream, only a URL the host made of a file is shown.
        let Some(url) = url.filter(|url| url.starts_with("data:")) else {
            return Ok(NeutralNode::Empty);
        };
        return Ok(NeutralNode::Element {
            component,
            key,
            props: BTreeMap::from([("url".to_owned(), Value::String(url))]),
            style: BTreeMap::from([
                ("flex".to_owned(), 1.into()),
                ("backgroundColor".to_owned(), "white".into()),
            ]),
            accessibility_role: None,
            accessibility_label: None,
            events: BTreeMap::new(),
            children: Vec::new(),
        });
    }
    if component == HostComponentKind::AgentChat {
        return neutralize_agent_chat(&props_object, key, context);
    }
    if component == HostComponentKind::SidebarFooterIcon {
        return neutralize_footer_icon(
            &props_object,
            key,
            instance_id,
            context,
            depth,
            path,
            event_handlers,
        );
    }
    if component == HostComponentKind::Shortcut {
        let action = props_object.get(js_string!("action"), context)?;
        return Ok(match crate::shortcuts::known_action(&action, context)? {
            crate::shortcuts::KnownAction::Skipped(_) => NeutralNode::Empty,
            crate::shortcuts::KnownAction::Registered(action) => NeutralNode::Element {
                component,
                key,
                props: BTreeMap::from([("action".to_owned(), Value::String(action))]),
                style: BTreeMap::new(),
                accessibility_role: None,
                accessibility_label: None,
                events: BTreeMap::new(),
                children: Vec::new(),
            },
        });
    }
    if component == HostComponentKind::SidebarRow {
        let footer = sidebar_footer_item(instance_id, context)?;
        if footer.as_ref().is_some_and(|item| item.icon) {
            return Err(boa_engine::JsNativeError::error()
                .with_message(
                    "SidebarRow cannot render inside addSidebarFooterIcon; use SidebarFooterIcon",
                )
                .into());
        }
        let handle = HostStateHandle::get(context)?;
        let title = {
            let state = handle.0.borrow();
            state
                .instances
                .get(&instance_id)
                .and_then(|i| state.sidebar_header_items.get(&i.registration_id))
                .map(|item| item.metadata.title.clone())
                .or(footer.map(|item| item.title))
                .unwrap_or_default()
        };
        let label = props_object
            .get(js_string!("label"), context)?
            .as_string()
            .map(|s| s.to_std_string_escaped())
            .unwrap_or(title);
        props.insert("label".into(), Value::String(label));
        props.insert(
            "active".into(),
            Value::Bool(
                props_object
                    .get(js_string!("active"), context)?
                    .to_boolean(),
            ),
        );
        match crate::host::parse_icon(&props_object, context) {
            Ok(Some(icon)) => {
                props.insert("icon".into(), serde_json::json!(icon));
            }
            Ok(None) => {}
            Err(_) => {
                let mut state = handle.0.borrow_mut();
                if !state.warned_invalid_sidebar_icon {
                    state.warned_invalid_sidebar_icon = true;
                    emit_event(
                        &state.shared,
                        PluginUiEvent::Console {
                            stream: ConsoleStream::Stderr,
                            message: "SidebarRow omitted an unsupported icon".into(),
                        },
                    );
                }
            }
        }
    }
    if component == HostComponentKind::ComposerPill {
        return neutralize_composer_pill(
            &props_object,
            key,
            instance_id,
            context,
            depth,
            path,
            event_handlers,
        );
    }
    if component == HostComponentKind::ComposerControl {
        return neutralize_composer_control(
            &props_object,
            key,
            instance_id,
            context,
            depth,
            path,
            event_handlers,
        );
    }
    if component == HostComponentKind::WorkspaceRowBadge {
        return neutralize_row_badge(&props_object, key, instance_id, context);
    }
    if component == HostComponentKind::ProjectIcon {
        let project = props_object.get(js_string!("project"), context)?;
        for (name, member) in [("hostId", "hostId"), ("projectId", "id")] {
            let value = match project.as_object() {
                Some(project) => project.get(boa_engine::JsString::from(member), context)?,
                None => JsValue::undefined(),
            };
            let value = value.as_string().map(|s| s.to_std_string_escaped());
            props.insert(name.into(), Value::String(value.unwrap_or_default()));
        }
        let size = props_object.get(js_string!("size"), context)?.as_number();
        let size = size.filter(|size| size.is_finite() && *size > 0.0);
        props.insert("size".into(), Value::from(size.unwrap_or(16.0)));
        let name = props_object.get(js_string!("displayName"), context)?;
        if let Some(name) = name.as_string().map(|s| s.to_std_string_escaped())
            && !name.trim().is_empty()
        {
            props.insert("displayName".into(), Value::String(name));
        }
        return Ok(NeutralNode::Element {
            component,
            key,
            props,
            style: BTreeMap::new(),
            accessibility_role: None,
            accessibility_label: None,
            events: BTreeMap::new(),
            children: Vec::new(),
        });
    }
    if component == HostComponentKind::ProviderIcon {
        let provider = props_object
            .get(js_string!("provider"), context)?
            .as_string()
            .map(|s| s.to_std_string_escaped());
        let Some(provider) = provider.filter(|id| !id.trim().is_empty()) else {
            let handle = HostStateHandle::get(context)?;
            let mut state = handle.0.borrow_mut();
            if !state.warned_invalid_provider_icon {
                state.warned_invalid_provider_icon = true;
                emit_event(
                    &state.shared,
                    PluginUiEvent::Console {
                        stream: ConsoleStream::Stderr,
                        message: "ProviderIcon requires a non-empty provider string".into(),
                    },
                );
            }
            return Ok(NeutralNode::Empty);
        };
        props.insert("provider".into(), Value::String(provider));
        let size = props_object.get(js_string!("size"), context)?;
        let size = if size.as_number().is_some_and(|n| n.is_finite() && n >= 0.0) {
            size.to_json(context)?.unwrap_or(Value::from(24))
        } else {
            Value::from(24)
        };
        props.insert("size".into(), size);
        for name in ["hostId", "color"] {
            if let Some(s) = props_object
                .get(boa_engine::JsString::from(name), context)?
                .as_string()
            {
                props.insert(name.into(), Value::String(s.to_std_string_escaped()));
            }
        }
        if !props.contains_key("hostId") {
            let handle = HostStateHandle::get(context)?;
            let state = handle.0.borrow();
            if let Some(instance) = state.instances.get(&instance_id)
                && !instance.input.host_id.is_empty()
            {
                props.insert(
                    "hostId".into(),
                    Value::String(instance.input.host_id.clone()),
                );
            }
        }
        return Ok(NeutralNode::Element {
            component,
            key,
            props,
            style: BTreeMap::new(),
            accessibility_role: None,
            accessibility_label: None,
            events: BTreeMap::new(),
            children: Vec::new(),
        });
    }
    let mut style = BTreeMap::new();
    let mut events = BTreeMap::new();
    let mut accessibility_role = None;
    let mut accessibility_label = None;
    let mut children_values = Vec::new();
    let mut children = Vec::new();
    let mut trailing_children = Vec::new();
    let mut pressed_states = 0;
    if component == HostComponentKind::Pressable {
        pressed_states = press::current(instance_id, path, context)?;
    }
    // The states it is drawn from. None when the host can draw every state on its own.
    let mut live_states = 0;
    let mut child_opacity = None;

    for key_name in props_object.own_property_keys(context)? {
        let name = match &key_name {
            PropertyKey::String(string) => string.to_std_string_escaped(),
            PropertyKey::Index(index) => index.get().to_string(),
            PropertyKey::Symbol(_) => continue,
        };
        if component == HostComponentKind::SidebarRow
            && !matches!(name.as_str(), "id" | "onPress" | "trailing")
        {
            continue;
        }
        if component == HostComponentKind::SidebarRow && name == "trailing" {
            let mut handlers = BTreeMap::new();
            let result = props_object.get(key_name, context).and_then(|value| {
                neutralize_child(
                    value,
                    instance_id,
                    context,
                    &mut children,
                    depth,
                    &child_path(path, 0),
                    &mut handlers,
                )
            });
            if result.is_ok() {
                event_handlers.append(&mut handlers);
            } else {
                children.clear();
            }
            continue;
        }
        let value = props_object.get(key_name, context)?;
        match name.as_str() {
            "children" => match value.as_callable() {
                Some(render) if component == HostComponentKind::Pressable => {
                    // It may pass the states on to components, which read them later.
                    if render.get(js_string!("length"), context)?.to_boolean() {
                        live_states = press::PRESSED | press::FOCUSED | press::HOVERED;
                    }
                    let state = press::argument(&props_object, pressed_states, context)?;
                    children_values.push(render.call(&JsValue::undefined(), &[state], context)?);
                }
                _ => children_values.push(value),
            },
            "style" => {
                press::take_reads(context)?;
                merge_style(&value, &props_object, context, &mut style, 0)?;
                if component == HostComponentKind::Pressable
                    && let Some(function) = value.as_callable()
                {
                    let style_in = |active: u8, context: &mut Context| {
                        let state = press::argument(&props_object, active, context)?;
                        let value = function.call(&JsValue::undefined(), &[state], context)?;
                        let mut style = BTreeMap::new();
                        merge_style(&value, &props_object, context, &mut style, 0)?;
                        Ok::<_, JsError>(style)
                    };
                    let is_color = |name: &str| matches!(name, "backgroundColor" | "borderColor");
                    let others = |style: &BTreeMap<String, Value>| {
                        let mut others = style.clone();
                        others.retain(|name, _| !is_color(name));
                        others
                    };
                    // The host does not know the colors of the focus.
                    let focus = pressed_states & press::FOCUSED;
                    if focus != 0 {
                        style = style_in(focus, context)?;
                    }
                    let over = style_in(focus | press::HOVERED, context)?;
                    let down = style_in(focus | press::HOVERED | press::PRESSED, context)?;
                    let redrawn = press::take_reads(context)? & press::FOCUSED != 0
                        || others(&over) != others(&style)
                        || others(&down) != others(&over);
                    let mut hovered = BTreeMap::new();
                    for (name, mut colors) in [("hoverStyle", over), ("pressStyle", down)] {
                        colors.retain(|name, value| {
                            is_color(name)
                                // A pressed control is hovered too, so its own color must win.
                                && (style.get(name) != Some(value) || hovered.contains_key(name))
                        });
                        if !colors.is_empty() {
                            props.insert(name.to_owned(), serde_json::json!(colors));
                        }
                        hovered = colors;
                    }
                    if redrawn {
                        style = style_in(pressed_states, context)?;
                        live_states |= press::take_reads(context)?;
                    }
                }
            }
            "accessibilityRole" => {
                accessibility_role = value.as_string().map(|value| value.to_std_string_escaped());
            }
            "accessibilityLabel" => {
                accessibility_label = value.as_string().map(|value| value.to_std_string_escaped());
            }
            "trailing" if component == HostComponentKind::SettingsSection => {
                if !value.is_undefined() && !value.is_null() {
                    let mut nodes = Vec::new();
                    neutralize_child(
                        value,
                        instance_id,
                        context,
                        &mut nodes,
                        depth,
                        &format!("{path}/trailing"),
                        event_handlers,
                    )?;
                    trailing_children.push(NeutralNode::Element {
                        component: HostComponentKind::View,
                        key: Some(SETTINGS_SECTION_TRAILING_KEY.to_owned()),
                        props: BTreeMap::new(),
                        style: BTreeMap::new(),
                        accessibility_role: None,
                        accessibility_label: None,
                        events: BTreeMap::new(),
                        children: nodes,
                    });
                }
            }
            "key" | "ref" => {}
            event_name if event_name.starts_with("on") => {
                if let Some(function) = value.as_object().and_then(JsFunction::from_object) {
                    let function = if component == HostComponentKind::SettingsSwitch
                        && event_name == "onValueChange"
                    {
                        let next = !props_object.get(js_string!("value"), context)?.to_boolean();
                        boa_engine::NativeFunction::from_copy_closure_with_captures(
                            |_, _, (callback, next), context| {
                                callback.call(
                                    &JsValue::undefined(),
                                    &[JsValue::from(*next)],
                                    context,
                                )
                            },
                            (function, next),
                        )
                        .to_js_function(context.realm())
                    } else {
                        function
                    };
                    let handler_id =
                        register_event_handler(instance_id, function, context, event_handlers)?;
                    events.insert(event_name.to_owned(), handler_id);
                }
            }
            _ => {
                if let Some(json) = json_property_value(&value, context)? {
                    props.insert(name, json);
                }
            }
        }
    }

    if component == HostComponentKind::Pressable {
        if type_name == "TouchableOpacity" {
            live_states |= press::PRESSED;
            if pressed_states & press::PRESSED != 0 {
                let opacity = props.get("activeOpacity").and_then(Value::as_f64);
                style.insert("opacity".into(), opacity.unwrap_or(0.2).into());
            }
        }
        if type_name == "TouchableHighlight"
            && ["onPress", "onPressIn", "onPressOut", "onLongPress"]
                .iter()
                .any(|name| events.contains_key(*name))
        {
            live_states |= press::PRESSED;
            if pressed_states & press::PRESSED != 0 {
                let underlay = props.get("underlayColor").cloned();
                style.insert(
                    "backgroundColor".into(),
                    underlay.unwrap_or_else(|| "black".into()),
                );
                let opacity = props.get("activeOpacity").and_then(Value::as_f64);
                child_opacity = Some(opacity.unwrap_or(0.85));
            }
        }
        let long_press = events.remove("onLongPress");
        let long_press = long_press.and_then(|id| event_handlers.remove(&id));
        let delay = |name: &str, least: f64, default: f64| {
            let delay = props.get(name).and_then(Value::as_f64);
            delay.unwrap_or(default).max(least)
        };
        // As long as react-native-web waits.
        let wait = delay("delayLongPress", 10.0, 450.0) + delay("delayPressIn", 0.0, 50.0);
        let events = &mut events;
        press::listen(
            instance_id,
            path,
            live_states,
            pressed_states,
            long_press.map(|handler| (wait, handler)),
            events,
            event_handlers,
            context,
        )?;
    }
    if component == HostComponentKind::Icon
        && let Some(svg) = props.get("icon").and_then(|icon| icon["svg"].as_str())
    {
        if crate::host::validate_inline_svg(svg).is_err() {
            return Ok(NeutralNode::Empty);
        }
        let icon = PluginIcon::InlineSvg(svg.to_owned());
        props.insert("icon".into(), serde_json::json!(icon));
    }
    if type_name == "ScrollView" {
        props
            .entry("scrollEnabled".to_owned())
            .or_insert(Value::Bool(true));
    }
    if type_name == "ActivityIndicator" {
        if props.get("animating") == Some(&Value::Bool(false)) {
            return Ok(NeutralNode::Empty);
        }
        children_values = vec![js_string!("Loading…").into()];
    }
    if type_name == "StreamedText"
        && let Ok(text) = props_object.get(js_string!("text"), context)
        && !text.is_undefined()
    {
        children_values = vec![text];
    }
    if type_name == "Image"
        && let Some(source) = props.get("source")
    {
        props.insert("src".into(), source.clone());
    }
    if type_name == "TextInput" || type_name == "SettingsInput" {
        if let Some(placeholder) = props.get("placeholder").cloned() {
            props.entry("placeholder".to_owned()).or_insert(placeholder);
        }
        if props.contains_key("secureTextEntry") {
            props.insert("secure".into(), props["secureTextEntry"].clone());
        }
    }
    if type_name == "FlatList" {
        let data = props_object.get(js_string!("data"), context)?.as_object();
        let render_item = props_object
            .get(js_string!("renderItem"), context)?
            .as_object()
            .and_then(JsFunction::from_object);
        if let (Some(data), Some(render_item)) = (data, render_item) {
            if data.is_array() {
                let length = data
                    .get(js_string!("length"), context)?
                    .to_length(context)?;
                let rows = JsArray::new(context)?;
                for index in 0..length {
                    let item = data.get(index, context)?;
                    let key = flat_list_key(&props_object, &item, index, context)?;
                    let info = ObjectInitializer::new(context)
                        .property(
                            js_string!("item"),
                            item,
                            boa_engine::property::Attribute::all(),
                        )
                        .property(
                            js_string!("index"),
                            JsValue::from(index as f64),
                            boa_engine::property::Attribute::all(),
                        )
                        .build();
                    let rendered =
                        render_item.call(&JsValue::undefined(), &[info.into()], context)?;
                    rows.push(with_key(rendered, key, context)?, context)?;
                }
                children_values.push(rows.into());
            } else {
                children_values.clear();
            }
        }
    }
    let hides = |name: &str| props.get(name) == Some(&Value::Bool(false));
    let dialog = component == HostComponentKind::Modal && !hides("open") && !hides("visible");
    if dialog {
        with_shortcuts(context, crate::shortcuts::MountedShortcuts::enter_dialog)?;
    }
    for child in children_values {
        neutralize_children_value(
            child,
            instance_id,
            context,
            &mut children,
            depth,
            path,
            event_handlers,
        )?;
    }
    if dialog {
        with_shortcuts(context, crate::shortcuts::MountedShortcuts::leave_dialog)?;
    }
    if let (Some(opacity), Some(NeutralNode::Element { style, .. })) =
        (child_opacity, children.first_mut())
    {
        style.insert("opacity".into(), opacity.into());
    }
    children.extend(trailing_children);

    Ok(NeutralNode::Element {
        component,
        key,
        props,
        style,
        accessibility_role,
        accessibility_label,
        events,
        children,
    })
}

fn with_shortcuts(
    context: &Context,
    change: fn(&mut crate::shortcuts::MountedShortcuts),
) -> Result<(), JsError> {
    let handle = HostStateHandle::get(context)?;
    if let Some(rendering) = &mut handle.0.borrow_mut().rendering {
        change(&mut rendering.shortcuts);
    }
    Ok(())
}

/// The key React Native's `FlatList` gives a row: `keyExtractor`'s, or the item's `key` or `id`.
fn flat_list_key(
    props: &JsObject,
    item: &JsValue,
    index: u64,
    context: &mut Context,
) -> Result<Option<JsValue>, JsError> {
    let extractor = props.get(js_string!("keyExtractor"), context)?;
    if let Some(extractor) = extractor.as_callable() {
        let args = [item.clone(), JsValue::from(index as f64)];
        let key = extractor.call(&JsValue::undefined(), &args, context)?;
        return Ok(Some(key.to_string(context)?.into()));
    }
    let Some(item) = item.as_object() else {
        return Ok(None);
    };
    for name in [js_string!("key"), js_string!("id")] {
        let key = item.get(name, context)?;
        if !key.is_null_or_undefined() {
            return Ok(Some(key.to_string(context)?.into()));
        }
    }
    Ok(None)
}

/// The element with `key`; a value that is no element, or no key, leaves it as it is.
fn with_key(
    element: JsValue,
    key: Option<JsValue>,
    context: &mut Context,
) -> Result<JsValue, JsError> {
    let (Some(key), Some(object)) = (key, element.as_object()) else {
        return Ok(element);
    };
    if object.is_array() {
        return Ok(element);
    }
    let type_value = object.get(js_string!("type"), context)?;
    let props = object.get(js_string!("props"), context)?;
    let attribute = boa_engine::property::Attribute::all();
    Ok(ObjectInitializer::new(context)
        .property(js_string!("type"), type_value, attribute)
        .property(js_string!("key"), key, attribute)
        .property(js_string!("props"), props, attribute)
        .build()
        .into())
}

pub(crate) fn register_event_handler(
    instance_id: u64,
    function: JsFunction,
    context: &mut Context,
    event_handlers: &mut BTreeMap<u64, JsFunction>,
) -> Result<u64, JsError> {
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    if !state.instances.contains_key(&instance_id) {
        return Err(type_error(
            "component instance is unavailable for event registration",
        ));
    }
    let id = state.allocate_event_handler_id();
    event_handlers.insert(id, function);
    Ok(id)
}

fn merge_style(
    value: &JsValue,
    props: &JsObject,
    context: &mut Context,
    result: &mut BTreeMap<String, Value>,
    depth: usize,
) -> Result<(), JsError> {
    if depth >= MAX_TREE_DEPTH {
        return Err(type_error(
            "plugin UI style exceeded the neutral depth limit",
        ));
    }
    if let Some(callable) = value.as_callable() {
        let state = press::argument(props, 0, context)?;
        let resolved = callable.call(&JsValue::undefined(), &[state], context)?;
        return merge_style(&resolved, props, context, result, depth + 1);
    }
    let Some(object) = value.as_object() else {
        return Ok(());
    };
    if object.is_array() {
        let length = object
            .get(js_string!("length"), context)?
            .to_length(context)?;
        for index in 0..length {
            merge_style(
                &object.get(index, context)?,
                props,
                context,
                result,
                depth + 1,
            )?;
        }
        return Ok(());
    }
    for key in object.own_property_keys(context)? {
        let name = match &key {
            PropertyKey::String(string) => string.to_std_string_escaped(),
            PropertyKey::Index(index) => index.get().to_string(),
            PropertyKey::Symbol(_) => continue,
        };
        let value = object.get(key, context)?;
        if value.is_undefined() {
            result.remove(&name);
        } else if let Some(json) = json_property_value(&value, context)? {
            result.insert(name, json);
        }
    }
    Ok(())
}

fn json_property_value(value: &JsValue, context: &mut Context) -> Result<Option<Value>, JsError> {
    if value.is_undefined() || value.as_object().is_some_and(|object| object.is_callable()) {
        return Ok(None);
    }
    value.to_json(context).map_err(|error| {
        type_error(format!(
            "plugin UI property is not JSON-compatible: {error}"
        ))
    })
}
