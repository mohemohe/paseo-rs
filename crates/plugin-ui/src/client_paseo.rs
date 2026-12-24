//! The `paseo` SDK of client plugins (`client_paseo.js`) and the session it talks over.

use std::time::Duration;

use boa_engine::object::JsObject;
use boa_engine::object::builtins::{JsFunction, JsPromise};
use boa_engine::{Context, JsResult, JsString, JsValue, NativeFunction, Source};

use crate::host::{
    HostStateHandle, PendingOperation, SubscriptionObserver, fetch_timeline, open_subscription,
    subscribe_timeline, subscription_handle, type_error,
};
use crate::runtime::WorkerCommand;
use crate::schema::PluginSchemaShape;
use crate::types::{HostCompletion, PluginSessionRequest};

/// The `paseo` object, one per runtime.
pub(crate) fn create(context: &mut Context) -> JsResult<JsObject> {
    type Native = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;
    let natives: [(&str, Native); 6] = [
        ("request", |_, args, context| request(args, true, context)),
        ("send", |_, args, context| request(args, false, context)),
        ("open", open),
        ("serverId", server_id),
        ("fetchTimeline", fetch_timeline),
        ("openTimeline", subscribe_timeline),
    ];
    let native = JsObject::with_object_proto(context.intrinsics());
    for (name, function) in natives {
        let function = NativeFunction::from_copy_closure(function).to_js_function(context.realm());
        native.set(JsString::from(name), function, true, context)?;
    }
    context
        .eval(Source::from_bytes(include_str!("client_paseo.js")))?
        .as_callable()
        .ok_or_else(|| type_error("invalid paseo factory"))?
        .call(&JsValue::undefined(), &[native.into()], context)?
        .as_object()
        .ok_or_else(|| type_error("invalid paseo factory"))
}

fn server_id(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let id = state.0.borrow().host.server_id();
    Ok(id.map_or_else(JsValue::undefined, |id| JsString::from(id).into()))
}

/// The message as JSON text and how many milliseconds to wait for its answer, 0 for no limit.
fn session_request(args: &[JsValue]) -> JsResult<PluginSessionRequest> {
    let message = args
        .first()
        .and_then(JsValue::as_string)
        .and_then(|text| serde_json::from_str(&text.to_std_string_escaped()).ok())
        .ok_or_else(|| type_error("a session message is required"))?;
    let timeout = args
        .get(1)
        .and_then(JsValue::as_number)
        .filter(|limit| limit.is_finite() && *limit > 0.0)
        .map(|limit| Duration::from_millis(limit as u64));
    Ok(PluginSessionRequest { message, timeout })
}

fn request(args: &[JsValue], answered: bool, context: &mut Context) -> JsResult<JsValue> {
    let request = session_request(args)?;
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
                method: request.kind().to_owned(),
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
    if answered {
        host.session_request(operation_id, request, completion);
    } else {
        host.session_send(request.message, completion);
    }
    Ok(promise.into())
}

fn open(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let request = session_request(args)?;
    let function = |index: usize| {
        args.get(index)
            .and_then(JsValue::as_object)
            .and_then(JsFunction::from_object)
    };
    let callback = function(2).ok_or_else(|| type_error("session handler required"))?;
    let closed = function(3);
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
        |host, events| host.session_subscribe(operation_id, request, events),
    )?;
    subscription_handle(operation_id, promise, context)
}
