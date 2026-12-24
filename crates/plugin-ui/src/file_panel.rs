//! `addFilePanel` and the file a file panel reads and writes through (`file_panel.js`).

use base64::Engine;
use boa_engine::object::builtins::{JsFunction, JsPromise, JsUint8Array};
use boa_engine::object::{JsObject, ObjectInitializer};
use boa_engine::property::Attribute;
use boa_engine::{
    Context, JsNativeError, JsResult, JsString, JsValue, NativeFunction, Source, js_string,
};

use crate::host::{
    ComponentRegistration, HostStateHandle, PendingOperation, Registration, RegistrationKind,
    SubscriptionObserver, component_function, emit_console, ensure_unique_contribution,
    open_subscription, parse_component_icon, registration_remover, required_plugin_text,
    required_string, subscription_handle, type_error, use_effect, use_ref, use_state,
    valid_contribution_id,
};
use crate::runtime::WorkerCommand;
use crate::types::{
    ConsoleStream, FilePanelInput, HostCompletion, PluginFilePanel, PluginFileRequest,
    PluginFileTarget, PluginPanelTab, PluginTabChange, PluginUiEvent, emit_event,
};

/// The exports of `file_panel.js`, one set per runtime.
pub(crate) fn exports(context: &mut Context) -> JsResult<JsObject> {
    let state = HostStateHandle::get(context)?;
    if let Some(exports) = state.0.borrow().file_panel_exports.clone() {
        return Ok(exports);
    }
    type Native = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;
    let natives = [
        use_ref as Native,
        use_state,
        use_effect,
        crate::host::jsx_create_element,
        request,
        watch,
        decode,
        encode,
    ]
    .map(|native| {
        NativeFunction::from_copy_closure(native)
            .to_js_function(context.realm())
            .into()
    });
    let exports = context
        .eval(Source::from_bytes(include_str!("file_panel.js")))?
        .as_callable()
        .ok_or_else(|| type_error("invalid file panel factory"))?
        .call(&JsValue::undefined(), &natives, context)?
        .as_object()
        .ok_or_else(|| type_error("invalid file panel factory"))?;
    state.0.borrow_mut().file_panel_exports = Some(exports.clone());
    Ok(exports)
}

/// The component the host mounts for a plugin's: `file_panel.js` gives it its tab, and its file.
pub(crate) fn wrap(kind: &str, component: JsValue, context: &mut Context) -> JsResult<JsFunction> {
    exports(context)?
        .get(JsString::from(kind), context)?
        .as_callable()
        .ok_or_else(|| type_error("invalid file panel factory"))?
        .call(&JsValue::undefined(), &[component], context)?
        .as_object()
        .and_then(JsFunction::from_object)
        .ok_or_else(|| type_error("invalid file panel factory"))
}

/// Upstream's selector entries: trimmed names without separators or wildcards.
fn entries(
    value: &JsValue,
    extensions: bool,
    context: &mut Context,
) -> JsResult<Option<Vec<String>>> {
    let Some(serde_json::Value::Array(entries)) = value.to_json(context)? else {
        return Ok(None);
    };
    Ok(entries
        .into_iter()
        .map(|entry| {
            let entry = entry.as_str()?;
            let valid = !entry.is_empty()
                && entry.trim() == entry
                && !entry.contains(['\\', '/', '*', '?'])
                && !(extensions && entry.contains('.'));
            valid.then(|| entry.to_owned())
        })
        .collect())
}

pub(crate) fn add_file_panel(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("addFilePanel expects a registration object"))?;
    let id = required_string(&source, "id", context)?.trim().to_owned();
    if !valid_contribution_id(&id) {
        return Err(type_error(format!("Invalid file panel id: {id}")));
    }
    let title = required_plugin_text(&source, "title", context)?;
    let icon = source.get(js_string!("icon"), context)?;
    if icon.is_null_or_undefined() {
        return Err(type_error(format!("File panel {id} has no icon")));
    }
    let icon = parse_component_icon(&source, context)?;
    let invalid = || type_error(format!("File panel {id} has invalid selector"));
    let files = source
        .get(js_string!("files"), context)?
        .as_object()
        .filter(|files| !files.is_array())
        .ok_or_else(invalid)?;
    let mut unknown = Vec::new();
    for key in files.own_property_keys(context)? {
        let key = key.to_string();
        if !matches!(key.as_str(), "extensions" | "filenames") {
            unknown.push(key);
        }
    }
    let warn = |message: String, context: &mut Context| {
        emit_console(
            &[JsString::from(message).into()],
            ConsoleStream::Stderr,
            context,
        )
    };
    if !unknown.is_empty() {
        let keys = unknown.join(", ");
        warn(
            format!("[Plugins] File panel {id} ignored unknown matcher keys: {keys}"),
            context,
        )?;
    }
    let value = files.get(js_string!("extensions"), context)?;
    let extensions = if value.is_undefined() && !unknown.is_empty() {
        Vec::new()
    } else {
        entries(&value, true, context)?.ok_or_else(invalid)?
    };
    let value = files.get(js_string!("filenames"), context)?;
    let filenames = if value.is_undefined() {
        Vec::new()
    } else {
        entries(&value, false, context)?.ok_or_else(invalid)?
    };
    if extensions.is_empty() && filenames.is_empty() {
        if unknown.is_empty() {
            return Err(invalid());
        }
        warn(
            format!("[Plugins] Skipping file panel {id}: no supported file matchers"),
            context,
        )?;
        let nothing = NativeFunction::from_copy_closure(|_, _, _| Ok(JsValue::undefined()));
        return Ok(nothing.to_js_function(context.realm()).into());
    }
    crate::host::panel_min_width(&source, &format!("File panel {id}"), context)?;
    let component = source.get(js_string!("Component"), context)?;
    if component_function(&component, context)?.is_none() {
        return Err(type_error(format!("File panel {id} is not a component")));
    }
    let component = wrap("filePanel", component, context)?;
    let handle = HostStateHandle::get(context)?;
    let registration_id = {
        let mut state = handle.0.borrow_mut();
        ensure_unique_contribution(&state, RegistrationKind::FilePanel, &id)?;
        let registration_id = state.allocate_registration_id();
        state.file_panels.insert(
            registration_id,
            ComponentRegistration {
                registration_id,
                metadata: PluginFilePanel {
                    id,
                    title,
                    icon,
                    extensions,
                    filenames,
                },
                component,
            },
        );
        state.registrations.insert(
            registration_id,
            Registration {
                kind: RegistrationKind::FilePanel,
                source,
            },
        );
        state.publish_contributions();
        registration_id
    };
    Ok(registration_remover(registration_id, context))
}

/// What `file_panel.js` turns into the component's `params`, `file` and `tab`.
pub(crate) fn extend_props(
    props: &JsObject,
    file: &FilePanelInput,
    instance_id: u64,
    context: &mut Context,
) -> JsResult<()> {
    let mut params = serde_json::json!({ "path": file.path });
    if let Some((start, end)) = file.line {
        params["lineStart"] = start.into();
        params["lineEnd"] = end.into();
    }
    let target = serde_json::json!({
        "cwd": file.target.cwd,
        "path": file.target.path,
        "absolutePath": file.absolute_path,
    });
    for (name, value) in [("params", params), ("target", target)] {
        let value = JsValue::from_json(&value, context)?;
        props.create_data_property_or_throw(JsString::from(name), value, context)?;
    }
    let closed = NativeFunction::from_copy_closure_with_captures(tab_closed, (instance_id,))
        .to_js_function(context.realm());
    props.create_data_property_or_throw(js_string!("closed"), closed, context)?;
    props.create_data_property_or_throw(js_string!("revision"), file.revision as f64, context)?;
    props.create_data_property_or_throw(js_string!("holdWrites"), file.hold_writes, context)?;
    Ok(())
}

/// What `file_panel.js` turns into the `tab` prop of a workspace, agent or file panel.
pub(crate) fn tab(
    id: &str,
    state: Option<&serde_json::Value>,
    instance_id: u64,
    context: &mut Context,
) -> JsResult<JsObject> {
    let state = state.map_or(Ok(JsValue::undefined()), |state| {
        JsValue::from_json(state, context)
    })?;
    let bound = |changed: fn(&JsValue, &[JsValue], &(u64,), &mut Context) -> JsResult<JsValue>| {
        NativeFunction::from_copy_closure_with_captures(changed, (instance_id,))
    };
    Ok(ObjectInitializer::new(context)
        .property(js_string!("id"), JsString::from(id), Attribute::all())
        .property(js_string!("state"), state, Attribute::all())
        .function(bound(set_modified), js_string!("setModified"), 1)
        .function(bound(set_title), js_string!("setTitle"), 1)
        .function(bound(set_state), js_string!("setState"), 1)
        .build())
}

/// Whether the unmounted panel's tab was closed. Asked once, by the panel's last cleanup.
fn tab_closed(
    _: &JsValue,
    _: &[JsValue],
    (instance_id,): &(u64,),
    context: &mut Context,
) -> JsResult<JsValue> {
    let handle = HostStateHandle::get(context)?;
    let closed = handle.0.borrow_mut().closed_file_tabs.remove(instance_id);
    Ok(closed.into())
}

fn set_modified(
    _: &JsValue,
    args: &[JsValue],
    (instance_id,): &(u64,),
    context: &mut Context,
) -> JsResult<JsValue> {
    let modified = args.first().is_some_and(JsValue::to_boolean);
    tab_changed(*instance_id, PluginTabChange::Modified(modified), context)
}

fn set_title(
    _: &JsValue,
    args: &[JsValue],
    (instance_id,): &(u64,),
    context: &mut Context,
) -> JsResult<JsValue> {
    let title = args
        .first()
        .and_then(JsValue::as_string)
        .map(|title| title.to_std_string_escaped().trim().to_owned())
        .unwrap_or_default();
    tab_changed(*instance_id, PluginTabChange::Title(title), context)
}

fn set_state(
    _: &JsValue,
    args: &[JsValue],
    (instance_id,): &(u64,),
    context: &mut Context,
) -> JsResult<JsValue> {
    let state = args.first().cloned().unwrap_or_default();
    let state = state.to_json(context)?;
    tab_changed(*instance_id, PluginTabChange::State(state), context)
}

fn tab_changed(
    instance_id: u64,
    change: PluginTabChange,
    context: &mut Context,
) -> JsResult<JsValue> {
    let handle = HostStateHandle::get(context)?;
    let state = handle.0.borrow();
    if let Some(instance) = state.instances.get(&instance_id) {
        let input = &instance.input;
        let file = input.file.as_ref();
        let panel_id = file.and_then(|file| {
            let id = instance.panel_id.strip_prefix("file:")?;
            id.strip_suffix(&file.tab_id)?.strip_suffix(':')
        });
        let tab = PluginPanelTab {
            panel_id: panel_id.unwrap_or(&instance.panel_id).to_owned(),
            location: input.location.clone(),
            workspace_id: input.workspace_id.clone(),
            agent_id: input.agent_id.clone(),
            file: file.map(|file| (file.tab_id.clone(), file.path.clone())),
        };
        emit_event(&state.shared, PluginUiEvent::TabChanged { tab, change });
    }
    Ok(JsValue::undefined())
}

fn field(object: &JsObject, name: &str, context: &mut Context) -> JsResult<Option<String>> {
    Ok(object
        .get(JsString::from(name), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped()))
}

fn target(input: &JsObject, context: &mut Context) -> JsResult<PluginFileTarget> {
    Ok(PluginFileTarget {
        cwd: required_string(input, "cwd", context)?,
        path: required_string(input, "path", context)?,
    })
}

fn input(args: &[JsValue]) -> JsResult<JsObject> {
    args.first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("expected a file request"))
}

fn request(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let input = input(args)?;
    let target = target(&input, context)?;
    let request = if field(&input, "kind", context)?.as_deref() == Some("write") {
        PluginFileRequest::Write {
            target,
            content: field(&input, "content", context)?.unwrap_or_default(),
            base64: field(&input, "contentEncoding", context)?.is_some(),
            expected_modified_at: field(&input, "expectedModifiedAt", context)?.unwrap_or_default(),
            expected_revision: field(&input, "expectedRevision", context)?,
        }
    } else {
        PluginFileRequest::Read { target }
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
                output: crate::PluginSchemaShape::Unknown,
                method: "file".to_owned(),
            },
        );
        (operation_id, state.host.clone(), state.commands.clone())
    };
    let completion = HostCompletion::new(move |result| {
        let _ = commands.send(WorkerCommand::RpcCompleted {
            operation_id,
            result,
        });
    });
    host.file_request(request, completion);
    Ok(promise.into())
}

fn watch(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let target = target(&input(args)?, context)?;
    let function = |index: usize| {
        args.get(index)
            .and_then(JsValue::as_object)
            .and_then(JsFunction::from_object)
    };
    let callback = function(1).ok_or_else(|| type_error("file observer required"))?;
    let closed = function(2);
    let operation_id = HostStateHandle::get(context)?
        .0
        .borrow_mut()
        .allocate_operation_id();
    let (promise, ready) = JsPromise::new_pending(context);
    open_subscription(
        operation_id,
        crate::PluginSchemaShape::Unknown,
        SubscriptionObserver::Client { callback, closed },
        Some(ready),
        None,
        context,
        |host, events| host.watch_file(operation_id, target, events),
    )?;
    subscription_handle(operation_id, promise, context)
}

fn bytes(args: &[JsValue], context: &mut Context) -> JsResult<Vec<u8>> {
    let array = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| JsNativeError::typ().with_message("expected a Uint8Array"))?;
    JsUint8Array::from_object(array)?.to_vec(context)
}

/// Like `TextDecoder`: drops a byte order mark and replaces malformed sequences.
fn decode(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let bytes = bytes(args, context)?;
    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes));
    Ok(JsString::from(text.as_ref()).into())
}

fn encode(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let bytes = bytes(args, context)?;
    let text = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(JsString::from(text.as_str()).into())
}
