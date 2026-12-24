//! Subscriptions stay on the owning Boa thread. Only integer IDs are
//! captured by native JS callbacks. Drop map borrows before calling JS or
//! the event sink, since serializing a value can itself run plugin code.
use super::{
    PluginWorker, create_handler_context, describe_js_value, pump_jobs, rpc_handler_error,
    runtime_limit_error, serialization_error_as_plugin, serialize_transport,
};
use crate::{PluginError, PluginHostEvent, PluginHostEventSink, PluginOutput, PluginSchemaShape};
use boa_engine::object::builtins::JsFunction;
use boa_engine::{
    Context, JsNativeError, JsObject, JsResult, JsValue, NativeFunction, Source, js_string,
};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

struct Subscription {
    schema: PluginSchemaShape,
    sink: Arc<PluginHostEventSink>,
    release: JsFunction,
    paseo: Option<JsObject>,
}

type Active = Rc<RefCell<BTreeMap<u64, Rc<Subscription>>>>;

pub(super) struct Subscriptions {
    start: JsFunction,
    active: Active,
}

impl Subscriptions {
    pub(super) fn new(context: &mut Context) -> Result<Self, PluginError> {
        let start = context
            .eval(Source::from_bytes(concat!(
                include_str!("subscriptions.js"),
                "((",
                include_str!("abort.js"),
                ")({}))"
            )))
            .map_err(|error| {
                PluginError::invalid_bundle(format!("subscription setup failed: {error}"))
            })?
            .as_object()
            .and_then(JsFunction::from_object)
            .ok_or_else(|| PluginError::invalid_bundle("missing subscription setup function"))?;
        let active = Active::default();
        context.insert_data(active.clone());
        Ok(Self { start, active })
    }
}

impl PluginWorker {
    pub(super) fn cancel_inactive_timers(&self, id: u64) {
        if !self.subscriptions.active.borrow().contains_key(&id) {
            self.timers.borrow_mut().cancel(id);
        }
    }

    pub(super) fn subscribe(
        &mut self,
        subscription_id: u64,
        method: &str,
        input: Option<Value>,
        sink: Arc<PluginHostEventSink>,
        ack: Box<dyn FnOnce() + Send>,
    ) -> Result<(), PluginError> {
        let caller = self.caller.take();
        if self
            .subscriptions
            .active
            .borrow()
            .contains_key(&subscription_id)
        {
            return Err(PluginError::transport("duplicate subscription id"));
        }
        let (handler, input, schema) = self.prepare_handler(method, input, true)?;
        let emit = NativeFunction::from_copy_closure(move |_, args, context| {
            emit_event(subscription_id, args, context)
        })
        .to_js_function(self.context.realm());
        let closed = NativeFunction::from_copy_closure(move |_, args, context| {
            let subscription = context
                .get_data::<Active>()
                .and_then(|active| active.borrow_mut().remove(&subscription_id));
            if let Some(subscription) = subscription {
                context
                    .get_data::<super::timers::Timers>()
                    .unwrap()
                    .borrow_mut()
                    .cancel(subscription_id);
                let error = args
                    .first()
                    .map(|reason| describe_js_value(reason, context));
                if let Some(paseo) = &subscription.paseo {
                    let dispose = paseo.get(js_string!("dispose"), context)?;
                    if let Some(dispose) = dispose.as_callable() {
                        dispose.call(&paseo.clone().into(), &[], context)?;
                    }
                }
                (subscription.sink)(&PluginHostEvent::SubscriptionClosed {
                    subscription_id,
                    error,
                });
            }
            Ok(JsValue::undefined())
        })
        .to_js_function(self.context.realm());
        let (context, paseo) = create_handler_context(&mut self.context, caller)?;
        let release = self.subscriptions.start.call(
            &JsValue::undefined(),
            &[
                handler.into(),
                input,
                context.into(),
                emit.into(),
                closed.into(),
            ],
            &mut self.context,
        );
        let release = match release {
            Ok(value) => value
                .as_object()
                .and_then(JsFunction::from_object)
                .ok_or_else(|| PluginError::transport("missing subscription release function"))?,
            Err(error) => {
                let error =
                    runtime_limit_error("subscription setup", &error).unwrap_or_else(|| {
                        let reason = error
                            .into_opaque(&mut self.context)
                            .map(|reason| describe_js_value(&reason, &mut self.context))
                            .unwrap_or_else(|error| error.to_string());
                        rpc_handler_error(method, reason)
                    });
                let _ = pump_jobs(&mut self.context, &self.executor, "subscription abort");
                self.dispose_api(paseo);
                return Err(error);
            }
        };
        self.subscriptions.active.borrow_mut().insert(
            subscription_id,
            Rc::new(Subscription {
                schema,
                sink,
                release,
                paseo,
            }),
        );
        ack();
        if let Err(error) = pump_jobs(&mut self.context, &self.executor, "subscription") {
            let _ = self.release(subscription_id, Some(error.to_string()));
        }
        Ok(())
    }

    pub(super) fn release(
        &mut self,
        subscription_id: u64,
        error: Option<String>,
    ) -> Result<(), PluginError> {
        let Some(subscription) = self
            .subscriptions
            .active
            .borrow_mut()
            .remove(&subscription_id)
        else {
            return Ok(());
        };
        self.timers.borrow_mut().owner = Some(subscription_id);
        let result = subscription
            .release
            .call(&JsValue::undefined(), &[], &mut self.context)
            .map_err(|error| PluginError::Cleanup {
                message: error.to_string(),
            });
        let jobs = pump_jobs(&mut self.context, &self.executor, "subscription cleanup");
        self.dispose_api(subscription.paseo.clone());
        self.timers.borrow_mut().owner = None;
        self.timers.borrow_mut().cancel(subscription_id);
        if error.is_some() {
            (subscription.sink)(&PluginHostEvent::SubscriptionClosed {
                subscription_id,
                error,
            });
        }
        result.and(jobs)
    }

    pub(super) fn release_all(&mut self) {
        let ids: Vec<_> = self.subscriptions.active.borrow().keys().copied().collect();
        let plugin_id = self.state.0.borrow().plugin_id.clone();
        for id in ids {
            let _ = self.release(id, Some(format!("Plugin stopped: {plugin_id}")));
        }
    }
}

fn emit_event(subscription_id: u64, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let subscription = context
        .get_data::<Active>()
        .and_then(|active| active.borrow().get(&subscription_id).cloned());
    let Some(subscription) = subscription else {
        return Ok(JsValue::undefined());
    };
    let value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let event = serialize_transport(value, "event", context).map_err(|error| {
        JsNativeError::typ().with_message(serialization_error_as_plugin("push", error).to_string())
    })?;
    // Validate without sending the normalized output. The receiving client
    // parses the original event against its own copy of the contract.
    match &event {
        PluginOutput::Json(json) => {
            subscription
                .schema
                .validate_input(json.as_ref())
                .map_err(|message| JsNativeError::typ().with_message(message))?;
        }
        PluginOutput::Binary(_) if !subscription.schema.accepts_bytes() => {
            return Err(JsNativeError::typ()
                .with_message("event schema does not accept Uint8Array")
                .into());
        }
        PluginOutput::Binary(_) => {}
    }
    (subscription.sink)(&PluginHostEvent::SubscriptionEvent {
        subscription_id,
        event,
    });
    Ok(JsValue::undefined())
}
