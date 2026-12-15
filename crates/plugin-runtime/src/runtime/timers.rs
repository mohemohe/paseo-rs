use super::{PluginWorker, pump_jobs};
use crate::PluginError;
use boa_engine::{
    Context, JsNativeError, JsValue, NativeFunction, Source, object::builtins::JsFunction,
};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    rc::Rc,
    time::{Duration, Instant},
};

pub(super) type Timers = Rc<RefCell<Schedule>>;

struct Timer {
    due: Instant,
    period: Option<Duration>,
    callback: JsFunction,
    owner: Option<u64>,
}

#[derive(Default)]
pub(super) struct Schedule {
    pub(super) owner: Option<u64>,
    next_id: u32,
    entries: BTreeMap<u32, Timer>,
}

impl Schedule {
    fn earliest(&self) -> Option<(u32, Instant)> {
        self.entries
            .iter()
            .map(|(&id, t)| (id, t.due))
            .min_by_key(|&(_, due)| due)
    }

    pub(super) fn cancel(&mut self, owner: u64) {
        self.entries.retain(|_, t| t.owner != Some(owner));
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }
}

pub(super) fn install(context: &mut Context) -> Result<Timers, PluginError> {
    let timers = Timers::default();
    context.insert_data(timers.clone());
    let schedule = NativeFunction::from_copy_closure(|_, args, context| {
        let callback = args[0]
            .as_object()
            .and_then(JsFunction::from_object)
            .ok_or_else(|| JsNativeError::typ().with_message("expected timer callback"))?;
        let delay =
            Duration::from_millis((args[1].to_number(context)? as u64).clamp(1, i32::MAX as u64));
        let mut timers = context.get_data::<Timers>().unwrap().borrow_mut();
        timers.next_id = timers.next_id.wrapping_add(1);
        let id = timers.next_id;
        let owner = timers.owner;
        timers.entries.insert(
            id,
            Timer {
                callback,
                owner,
                due: Instant::now() + delay,
                period: args[2].to_boolean().then_some(delay),
            },
        );
        Ok(id.into())
    })
    .to_js_function(context.realm());
    let clear = NativeFunction::from_copy_closure(|_, args, context| {
        let id = args[0].to_u32(context)?;
        context
            .get_data::<Timers>()
            .unwrap()
            .borrow_mut()
            .entries
            .remove(&id);
        Ok(JsValue::undefined())
    })
    .to_js_function(context.realm());
    context
        .eval(Source::from_bytes(
            r#"
        ((schedule, clear) => {
            const timer = repeat => (fn, ms, ...args) => {
                if (typeof fn !== "function") throw new TypeError("expected timer callback");
                return schedule(() => fn(...args), ms, repeat);
            };
            globalThis.setTimeout = timer(false);
            globalThis.setInterval = timer(true);
            globalThis.clearTimeout = globalThis.clearInterval = id => clear(id);
            globalThis.queueMicrotask ??= fn => { Promise.resolve().then(fn); };
        })
    "#,
        ))
        .and_then(|init| {
            init.as_object().unwrap().call(
                &JsValue::undefined(),
                &[schedule.into(), clear.into()],
                context,
            )
        })
        .map_err(|error| PluginError::invalid_bundle(format!("timer setup failed: {error}")))?;
    Ok(timers)
}

impl PluginWorker {
    pub(super) fn next_timer_delay(&self) -> Option<Duration> {
        self.timers
            .borrow()
            .earliest()
            .map(|(_, due)| due.saturating_duration_since(Instant::now()))
    }

    pub(super) fn fire_due_timer(&mut self) {
        // Reschedule before entering JS so clearInterval works inside its own callback.
        let (callback, owner) = {
            let mut timers = self.timers.borrow_mut();
            let Some((id, _)) = timers.earliest() else {
                return;
            };
            let mut timer = timers.entries.remove(&id).unwrap();
            let owner = timer.owner;
            timers.owner = owner;
            let callback = timer.callback.clone();
            if let Some(period) = timer.period {
                timer.due = Instant::now() + period;
                timers.entries.insert(id, timer);
            }
            (callback, owner)
        };
        let result = callback
            .call(&JsValue::undefined(), &[], &mut self.context)
            .map_err(|e| e.to_string());
        let jobs = pump_jobs(&mut self.context, &self.executor, "timer").map_err(|e| e.to_string());
        self.timers.borrow_mut().owner = None;
        if let Err(error) = result.and(jobs) {
            if let Some(id) = owner {
                let _ = self.release(id, Some(error));
            } else {
                self.state
                    .0
                    .borrow()
                    .log_sink
                    .emit(crate::PluginLogStream::Runtime, error);
            }
        }
        if let Some(id) = owner {
            self.cancel_inactive_timers(id);
        }
    }
}
