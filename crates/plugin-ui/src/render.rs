use crate::host::{HostStateHandle, type_error};
use crate::types::{ConsoleStream, HostComponentKind, NeutralNode, PluginUiEvent, emit_event};
use boa_engine::object::JsObject;
use boa_engine::object::builtins::JsFunction;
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

fn neutralize_child(
    value: JsValue,
    instance_id: u64,
    context: &mut Context,
    output: &mut Vec<NeutralNode>,
    depth: usize,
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
        let length = object
            .get(js_string!("length"), context)?
            .to_length(context)?;
        for index in 0..length {
            neutralize_child(
                object.get(index, context)?,
                instance_id,
                context,
                output,
                depth + 1,
                event_handlers,
            )?;
        }
        return Ok(());
    }
    let type_value = object.get(js_string!("type"), context)?;
    if type_value
        .as_symbol()
        .and_then(|symbol| symbol.description())
        == Some(js_string!("Paseo JSX Fragment"))
    {
        if let Some(props) = object.get(js_string!("props"), context)?.as_object() {
            neutralize_child(
                props.get(js_string!("children"), context)?,
                instance_id,
                context,
                output,
                depth + 1,
                event_handlers,
            )?;
        }
        return Ok(());
    }
    output.push(neutralize_element(
        &object,
        type_value,
        instance_id,
        context,
        depth + 1,
        event_handlers,
    )?);
    Ok(())
}

fn neutralize_element(
    object: &JsObject,
    type_value: JsValue,
    instance_id: u64,
    context: &mut Context,
    depth: usize,
    event_handlers: &mut BTreeMap<u64, JsFunction>,
) -> Result<NeutralNode, JsError> {
    let Some(type_name) = type_value.as_string() else {
        return Err(type_error(
            "unsupported component type in plugin UI: expected a host component",
        ));
    };
    let type_name = type_name.to_std_string_escaped();
    let component = match type_name.as_str() {
        "View" | "ScrollView" => HostComponentKind::View,
        "Text" | "ActivityIndicator" => HostComponentKind::Text,
        "Pressable" => HostComponentKind::Pressable,
        "Markdown" => HostComponentKind::Markdown,
        "SidebarRow" => HostComponentKind::SidebarRow,
        "ExternalLink" => HostComponentKind::ExternalLink,
        "SettingsSection" => HostComponentKind::SettingsSection,
        "SettingsAction" => HostComponentKind::SettingsAction,
        "SettingsSwitch" => HostComponentKind::SettingsSwitch,
        "ProviderIcon" => HostComponentKind::ProviderIcon,
        other => {
            return Err(type_error(format!(
                "unsupported host component {other:?} in plugin UI"
            )));
        }
    };
    let key_value = object.get(js_string!("key"), context)?;
    let key = key_value
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .filter(|_| !key_value.is_null() && !key_value.is_undefined());
    let props_value = object.get(js_string!("props"), context)?;
    let props_object = props_value
        .as_object()
        .unwrap_or_else(|| JsObject::with_object_proto(context.intrinsics()));
    let mut props = BTreeMap::new();
    if component == HostComponentKind::SidebarRow {
        let handle = HostStateHandle::get(context)?;
        let title = {
            let state = handle.0.borrow();
            state
                .instances
                .get(&instance_id)
                .and_then(|i| state.sidebar_header_items.get(&i.registration_id))
                .map(|item| item.metadata.title.clone())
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
            // Commit optional content and its handlers only after the entire subtree succeeds.
            let mut handlers = BTreeMap::new();
            let result = props_object.get(key_name, context).and_then(|value| {
                neutralize_child(
                    value,
                    instance_id,
                    context,
                    &mut children,
                    depth,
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
            "children" => children_values.push(value),
            "style" => merge_style(&value, context, &mut style, 0)?,
            "accessibilityRole" => {
                accessibility_role = value.as_string().map(|value| value.to_std_string_escaped());
            }
            "accessibilityLabel" => {
                accessibility_label = value.as_string().map(|value| value.to_std_string_escaped());
            }
            "key" | "ref" => {}
            event_name if event_name.starts_with("on") => {
                if let Some(function) = value.as_object().and_then(JsFunction::from_object) {
                    // The desktop dispatches only an opaque ID. Bind the next
                    // controlled value on this render, regardless of prop order.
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
    for child in children_values {
        neutralize_child(
            child,
            instance_id,
            context,
            &mut children,
            depth,
            event_handlers,
        )?;
    }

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

fn register_event_handler(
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
    context: &mut Context,
    result: &mut BTreeMap<String, Value>,
    depth: usize,
) -> Result<(), JsError> {
    let Some(object) = value.as_object() else {
        return Ok(());
    };
    if object.is_array() {
        if depth >= MAX_TREE_DEPTH {
            return Err(type_error(
                "plugin UI style exceeded the neutral depth limit",
            ));
        }
        let length = object
            .get(js_string!("length"), context)?
            .to_length(context)?;
        for index in 0..length {
            merge_style(&object.get(index, context)?, context, result, depth + 1)?;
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
