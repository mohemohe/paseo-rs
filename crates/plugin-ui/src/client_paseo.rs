//! The `paseo` SDK of client plugins (`PLUGIN_SDK_JS`) and the session it talks over.

use std::time::Duration;

use boa_engine::object::JsObject;
use boa_engine::object::builtins::{JsFunction, JsPromise};
use boa_engine::{Context, JsResult, JsString, JsValue, NativeFunction, Source, js_string};

use crate::host::{
    HostStateHandle, PendingOperation, SubscriptionObserver, fetch_timeline, open_subscription,
    subscribe_timeline, subscription_handle, type_error,
};
use crate::runtime::WorkerCommand;
use crate::schema::PluginSchemaShape;
use crate::types::{
    HostCallError, HostCompletion, PluginClientHost, PluginSessionRequest, RpcEventSink, RpcOutput,
};

/// The `paseo` object, one per runtime, and the `{client, keep}` of `hosts.js`.
pub(crate) fn create(context: &mut Context) -> JsResult<(JsObject, JsObject)> {
    type Native = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;
    let natives: [(&str, Native); 8] = [
        ("request", |_, args, context| request(args, true, context)),
        ("send", |_, args, context| request(args, false, context)),
        ("open", open),
        ("connect", connect),
        ("info", info),
        ("serverId", server_id),
        ("fetchTimeline", fetch_timeline),
        ("openTimeline", subscribe_timeline),
    ];
    let native = JsObject::with_object_proto(context.intrinsics());
    for (name, function) in natives {
        let function = NativeFunction::from_copy_closure(function).to_js_function(context.realm());
        native.set(JsString::from(name), function, true, context)?;
    }
    let factory = context.eval(Source::from_bytes(paseo_plugin_runtime::PLUGIN_SDK_JS))?;
    let paseo = made(&factory, &[native.clone().into()], context)?;
    let hosts = context.eval(Source::from_bytes(include_str!("hosts.js")))?;
    let connected = NativeFunction::from_copy_closure(crate::host::paseo_host_connected)
        .to_js_function(context.realm());
    let hosts = made(&hosts, &[factory, native.into(), connected.into()], context)?;
    Ok((paseo, hosts))
}

/// What a factory of the runtime's own scripts returns.
fn made(factory: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsObject> {
    let invalid = || type_error("invalid paseo factory");
    let factory = factory.as_callable().ok_or_else(invalid)?;
    let made = factory.call(&JsValue::undefined(), args, context)?;
    made.as_object().ok_or_else(invalid)
}

fn server_id(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let id = state.0.borrow().host.server_id();
    Ok(id.map_or_else(JsValue::undefined, |id| JsString::from(id).into()))
}

/// The `id` of a connection opened with [`connect`].
pub(crate) fn connection(value: Option<&JsValue>) -> Option<u64> {
    value.and_then(JsValue::as_number).map(|id| id as u64)
}

/// The message as JSON text, how many milliseconds to wait for its answer, 0 for no limit, and
/// last the connection it goes over.
fn session_request(
    args: &[JsValue],
    connected: Option<&JsValue>,
) -> JsResult<PluginSessionRequest> {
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
    let connection = connection(connected);
    Ok(PluginSessionRequest {
        message,
        timeout,
        connection,
    })
}

type Completion = HostCompletion<Result<RpcOutput, HostCallError>>;

/// Starts a call of the host and returns the promise of its result.
pub(crate) fn call(
    method: &str,
    context: &mut Context,
    start: impl FnOnce(&dyn PluginClientHost, u64, Completion),
) -> JsResult<JsValue> {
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
                method: method.to_owned(),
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
    start(host.as_ref(), operation_id, completion);
    Ok(promise.into())
}

fn request(args: &[JsValue], answered: bool, context: &mut Context) -> JsResult<JsValue> {
    let request = session_request(args, args.get(2))?;
    let kind = request.kind().to_owned();
    call(&kind, context, |host, operation_id, completion| {
        if answered {
            host.session_request(operation_id, request, completion);
        } else {
            host.session_send(request, completion);
        }
    })
}

fn info(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let connection = connection(args.first());
    call("host info", context, |host, _, completion| {
        host.session_info(connection, completion);
    })
}

fn open(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let request = session_request(args, args.get(4))?;
    let (_, handle) = subscribe(args, 2, context, |host, operation_id, events| {
        host.session_subscribe(operation_id, request, events);
    })?;
    Ok(handle)
}

/// Connects to the host of an id; the handle has the `id` of the connection it keeps.
fn connect(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let server_id = args
        .first()
        .and_then(JsValue::as_string)
        .map(|id| id.to_std_string_escaped())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| type_error("a server id is required"))?;
    let (operation_id, handle) = subscribe(args, 1, context, |host, operation_id, events| {
        host.session_connect(operation_id, &server_id, events);
    })?;
    if let Some(handle) = handle.as_object() {
        let id = JsValue::from(operation_id as f64);
        handle.create_data_property_or_throw(js_string!("id"), id, context)?;
    }
    Ok(handle)
}

/// Opens a subscription whose event and close handlers start at `handlers` in the arguments.
fn subscribe(
    args: &[JsValue],
    handlers: usize,
    context: &mut Context,
    start: impl FnOnce(&dyn PluginClientHost, u64, RpcEventSink),
) -> JsResult<(u64, JsValue)> {
    let function = |index: usize| {
        args.get(index)
            .and_then(JsValue::as_object)
            .and_then(JsFunction::from_object)
    };
    let callback = function(handlers).ok_or_else(|| type_error("session handler required"))?;
    let closed = function(handlers + 1);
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
        |host, events| start(host, operation_id, events),
    )?;
    let handle = subscription_handle(operation_id, promise, context)?;
    Ok((operation_id, handle))
}
