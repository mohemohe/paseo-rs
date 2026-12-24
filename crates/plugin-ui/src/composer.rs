//! `addComposerItem` and `addNewWorkspaceItem`, and the composers that plugins read and command
//! (`composer.js`).

use boa_engine::object::JsObject;
use boa_engine::object::builtins::JsPromise;
use boa_engine::{Context, JsResult, JsString, JsValue, NativeFunction, Source, js_string};

use crate::host::{
    ComponentRegistration, HostStateHandle, PendingOperation, Registration, RegistrationKind,
    component_function, composer_pill_failed, ensure_unique_contribution, registration_remover,
    required_string, type_error, use_effect, use_ref, use_state, valid_contribution_id,
};
use crate::runtime::WorkerCommand;
use crate::types::{ComposerSurface, HostCallError, HostCompletion, PluginComposerRequest};

/// One thing a mounted component read of the composers. It renders again when that changes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ComposerRead {
    Composer(String),
    Focused,
    NewWorkspace,
}

impl ComposerRead {
    pub fn of<'a>(&self, composers: &'a crate::PluginComposers) -> Option<&'a str> {
        match self {
            Self::Composer(id) => composers.composers.get(id).map(String::as_str),
            Self::Focused => composers.focused.as_deref(),
            Self::NewWorkspace => composers.new_workspace.as_deref(),
        }
    }
}

/// The exports of `composer.js`, one set per runtime.
pub(crate) fn exports(context: &mut Context) -> JsResult<JsObject> {
    let state = HostStateHandle::get(context)?;
    if let Some(exports) = state.0.borrow().composer_exports.clone() {
        return Ok(exports);
    }
    type Native = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;
    let natives = [
        use_ref as Native,
        use_state,
        use_effect,
        crate::host::jsx_create_element,
        read,
        mounted,
        request,
        source_title,
        control_failed,
    ]
    .map(|native| {
        NativeFunction::from_copy_closure(native)
            .to_js_function(context.realm())
            .into()
    });
    let exports = context
        .eval(Source::from_bytes(include_str!("composer.js")))?
        .as_callable()
        .ok_or_else(|| type_error("invalid composer factory"))?
        .call(&JsValue::undefined(), &natives, context)?
        .as_object()
        .ok_or_else(|| type_error("invalid composer factory"))?;
    state.0.borrow_mut().composer_exports = Some(exports.clone());
    Ok(exports)
}

/// `composers(selector)` of a command's context and of the client.
pub(crate) fn composers(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    exports(context)?
        .get(js_string!("resolve"), context)?
        .as_callable()
        .ok_or_else(|| type_error("invalid composer factory"))?
        .call(&JsValue::undefined(), args, context)
}

pub(crate) fn add_composer_item(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    add_item(RegistrationKind::ComposerItem, args, context)
}

pub(crate) fn add_new_workspace_item(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    add_item(RegistrationKind::NewWorkspaceItem, args, context)
}

fn add_item(kind: RegistrationKind, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = if kind == RegistrationKind::ComposerItem {
        "composer item"
    } else {
        "new workspace item"
    };
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("expected { id, Component }"))?;
    let id = required_string(&source, "id", context)?.trim().to_owned();
    if !valid_contribution_id(&id) {
        return Err(type_error(format!("Invalid {name} id: {id}")));
    }
    let component = source.get(js_string!("Component"), context)?;
    let component = component_function(&component, context)?
        .ok_or_else(|| type_error(format!("{name} {id} is not a component")))?;
    let handle = HostStateHandle::get(context)?;
    let registration_id = {
        let mut state = handle.0.borrow_mut();
        ensure_unique_contribution(&state, kind, &id)?;
        let registration_id = state.allocate_registration_id();
        let items = if kind == RegistrationKind::ComposerItem {
            &mut state.composer_items
        } else {
            &mut state.new_workspace_items
        };
        items.insert(
            registration_id,
            ComponentRegistration {
                registration_id,
                metadata: id,
                component,
            },
        );
        state
            .registrations
            .insert(registration_id, Registration { kind, source });
        state.publish_contributions();
        registration_id
    };
    Ok(registration_remover(registration_id, context))
}

fn text(args: &[JsValue], index: usize) -> String {
    args.get(index)
        .and_then(JsValue::as_string)
        .map(|value| value.to_std_string_escaped())
        .unwrap_or_default()
}

fn optional(text: Option<&str>) -> JsValue {
    text.map_or_else(JsValue::null, |text| JsString::from(text).into())
}

fn read(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let read = match text(args, 0).as_str() {
        "composer" => ComposerRead::Composer(text(args, 1)),
        "focused" => ComposerRead::Focused,
        _ => ComposerRead::NewWorkspace,
    };
    let handle = HostStateHandle::get(context)?;
    let mut state = handle.0.borrow_mut();
    let value = optional(read.of(&state.composers));
    if let Some(id) = state.rendering.as_ref().map(|r| r.instance_id) {
        state.composer_readers.entry(id).or_default().insert(read);
    }
    Ok(value)
}

/// The composer or New workspace screen the component being rendered sits in.
fn mounted(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = text(args, 0);
    let handle = HostStateHandle::get(context)?;
    let state = handle.0.borrow();
    let instance = state
        .rendering
        .as_ref()
        .and_then(|rendering| state.instances.get(&rendering.instance_id));
    let id = match instance.and_then(|instance| instance.composer.as_ref()) {
        Some(ComposerSurface::Toolbar { composer, .. }) if kind == "composer" => Some(composer),
        Some(ComposerSurface::NewWorkspace { target, .. }) if kind == "newWorkspace" => {
            Some(target)
        }
        _ => None,
    };
    Ok(optional(id.map(String::as_str)))
}

/// The title of an attachment source this plugin added.
fn source_title(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = text(args, 0);
    let handle = HostStateHandle::get(context)?;
    let state = handle.0.borrow();
    let source = state.attachment_source(&id);
    Ok(optional(source.map(|source| source.title.as_str())))
}

/// A control's callback threw or rejected.
fn control_failed(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let error = args.first().cloned().unwrap_or_default();
    let message = match error.as_object() {
        Some(object) => object.get(js_string!("message"), context)?,
        None => JsValue::undefined(),
    };
    let message = if message.is_undefined() {
        error.to_string(context)?
    } else {
        message.to_string(context)?
    };
    composer_pill_failed(&JsValue::undefined(), &[message.into()], context)
}

fn request(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let input = args
        .first()
        .map_or(Ok(None), |input| input.to_json(context))?;
    let request: PluginComposerRequest = serde_json::from_value(input.unwrap_or_default())
        .map_err(|error| type_error(format!("Invalid composer command: {error}")))?;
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
                method: "composer".to_owned(),
            },
        );
        (operation_id, state.host.clone(), state.commands.clone())
    };
    let completion = HostCompletion::new(move |result: Result<(), HostCallError>| {
        let reply = match result {
            Ok(()) => serde_json::json!({}),
            Err(error) => serde_json::json!({ "error": error.message }),
        };
        let _ = commands.send(WorkerCommand::RpcCompleted {
            operation_id,
            result: Ok(crate::RpcOutput::Json(Some(reply))),
        });
    });
    host.composer_request(request, completion);
    Ok(promise.into())
}
