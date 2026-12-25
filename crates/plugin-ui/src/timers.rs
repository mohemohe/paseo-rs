use boa_engine::job::JobExecutor;
use boa_engine::{
    Context, JsNativeError, JsValue, NativeFunction, Source, object::builtins::JsFunction,
};
use paseo_plugin_runtime::{PluginError, PluginJobExecutor};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    rc::Rc,
    time::{Duration, Instant},
};

pub(crate) type Timers = Rc<RefCell<Schedule>>;

struct Timer {
    due: Instant,
    period: Option<Duration>,
    callback: JsFunction,
}

#[derive(Default)]
pub(crate) struct Schedule {
    next_id: u32,
    entries: BTreeMap<u32, Timer>,
}

impl Schedule {
    fn add(&mut self, timer: Timer) -> u32 {
        self.next_id = self.next_id.wrapping_add(1);
        self.entries.insert(self.next_id, timer);
        self.next_id
    }

    fn earliest(&self) -> Option<(u32, Instant)> {
        self.entries
            .iter()
            .map(|(&id, timer)| (id, timer.due))
            .min_by_key(|&(_, due)| due)
    }

    pub(crate) fn next_delay(&self) -> Option<Duration> {
        self.earliest()
            .map(|(_, due)| due.saturating_duration_since(Instant::now()))
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    fn pop_due(&mut self) -> Option<JsFunction> {
        let (id, _) = self.earliest()?;
        if self
            .entries
            .get(&id)
            .is_some_and(|timer| timer.due > Instant::now())
        {
            return None;
        }
        let mut timer = self.entries.remove(&id)?;
        let callback = timer.callback.clone();
        if let Some(period) = timer.period {
            timer.due = Instant::now() + period;
            self.entries.insert(id, timer);
        }
        Some(callback)
    }
}

/// Runs `callback` once after `delay`, unless the plugin stops first.
pub(crate) fn once(context: &Context, delay: Duration, callback: JsFunction) {
    if let Some(timers) = context.get_data::<Timers>() {
        let due = Instant::now() + delay;
        timers.borrow_mut().add(Timer {
            due,
            period: None,
            callback,
        });
    }
}

pub(crate) fn install(context: &mut Context) -> Result<Timers, PluginError> {
    let timers: Timers = Rc::new(RefCell::new(Schedule::default()));
    context.insert_data(timers.clone());
    let schedule = NativeFunction::from_copy_closure(|_, args, context| {
        let callback = args[0]
            .as_object()
            .and_then(JsFunction::from_object)
            .ok_or_else(|| JsNativeError::typ().with_message("expected timer callback"))?;
        let delay =
            Duration::from_millis((args[1].to_number(context)? as u64).clamp(1, i32::MAX as u64));
        let mut timers = context.get_data::<Timers>().unwrap().borrow_mut();
        let id = timers.add(Timer {
            callback,
            due: Instant::now() + delay,
            period: args[2].to_boolean().then_some(delay),
        });
        Ok(JsValue::from(id))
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
            globalThis.setImmediate ??= (fn, ...args) => schedule(() => fn(...args), 0, false);
            globalThis.clearImmediate ??= id => clear(id);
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

pub(crate) fn fire_next(
    timers: &Timers,
    context: &mut Context,
    executor: &Rc<PluginJobExecutor>,
) -> Result<(), PluginError> {
    let Some(callback) = timers.borrow_mut().pop_due() else {
        return Ok(());
    };
    let result = callback.call(&JsValue::undefined(), &[], context);
    let jobs = executor.clone().run_jobs(context);
    result.map_err(|error| PluginError::job("timer", error.to_string()))?;
    jobs.map_err(|error| PluginError::job("timer", error.to_string()))?;
    Ok(())
}
