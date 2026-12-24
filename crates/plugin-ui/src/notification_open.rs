//! `client.onNotificationOpen`: what a plugin does when the user opens one of its notifications.
use boa_engine::object::JsObject;
use boa_engine::object::builtins::{JsArray, JsPromise};
use boa_engine::{Context, JsResult, JsString, JsValue, NativeFunction, js_string};

use crate::PluginUiEvent;
use crate::host::{
    HostStateHandle, Registration, RegistrationKind, emit_console, plugin_error,
    registration_remover,
};
use crate::types::{ConsoleStream, emit_event};

/// A notification of the plugin that the user opened.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginNotificationOpened {
    pub notification_id: String,
    /// What the plugin's server sent along.
    pub data: Option<serde_json::Value>,
}

pub(crate) fn on_notification_open(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let handler = args
        .first()
        .and_then(JsValue::as_object)
        .filter(|handler| handler.is_callable())
        .ok_or_else(|| plugin_error("onNotificationOpen takes a callback function"))?;
    let state = HostStateHandle::get(context)?;
    let registration = Registration {
        kind: RegistrationKind::NotificationOpenHandler,
        source: handler,
    };
    let registration_id = {
        let mut state = state.0.borrow_mut();
        let registration_id = state.allocate_registration_id();
        state.registrations.insert(registration_id, registration);
        registration_id
    };
    Ok(registration_remover(registration_id, context))
}

/// Runs the handlers one after another. A `NotificationOpened` event tells whether one of them
/// took care of it.
pub(crate) fn open(
    opened: &PluginNotificationOpened,
    capabilities: &JsObject,
    context: &mut Context,
) -> JsResult<()> {
    let state = HostStateHandle::get(context)?;
    let handlers: Vec<JsValue> = {
        let state = state.0.borrow();
        let handlers = state.registrations.values();
        handlers
            .filter(|own| own.kind == RegistrationKind::NotificationOpenHandler)
            .map(|own| own.source.clone().into())
            .collect()
    };
    let id = opened.notification_id.clone();
    if handlers.is_empty() {
        finished(id, false, context)?;
        return Ok(());
    }
    capabilities.set(
        js_string!("navigation"),
        crate::runtime::host_navigation(false, context),
        true,
        context,
    )?;
    let source = boa_engine::Source::from_bytes(include_str!("notification_open.js"));
    let run = context.eval(source)?;
    let run = run
        .as_callable()
        .expect("notification_open.js is a function");
    let handlers = JsArray::from_iter(handlers, context);
    let data = match &opened.data {
        Some(data) => JsValue::from(JsString::from(data.to_string())),
        None => JsValue::undefined(),
    };
    let warn = NativeFunction::from_fn_ptr(warn).to_js_function(context.realm());
    let args = [
        handlers.into(),
        capabilities.clone().into(),
        JsString::from(id.as_str()).into(),
        data,
        warn.into(),
    ];
    let result = run.call(&JsValue::undefined(), &args, context)?;
    let promise = result.as_object().expect("an async function's promise");
    let done = NativeFunction::from_copy_closure_with_captures(
        |_, args, id: &String, context| {
            let handled = args.first().is_some_and(JsValue::to_boolean);
            finished(id.clone(), handled, context)
        },
        id,
    )
    .to_js_function(context.realm());
    JsPromise::from_object(promise)?.then(Some(done), None, context)?;
    Ok(())
}

pub(crate) fn finished(
    notification_id: String,
    handled: bool,
    context: &mut Context,
) -> JsResult<JsValue> {
    emit_event(
        &HostStateHandle::get(context)?.0.borrow().shared,
        PluginUiEvent::NotificationOpened {
            notification_id,
            handled,
        },
    );
    Ok(JsValue::undefined())
}

fn warn(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let label = JsString::from("[Plugins] onNotificationOpen handler failed");
    let error = args.first().cloned().unwrap_or_default();
    emit_console(&[label.into(), error], ConsoleStream::Stderr, context)
}
