//! What a `Pressable` tells its function `style` and `children` about, and the events that keep it
//! up to date. The host draws a color that changes under the pointer on its own. What else changes
//! is drawn again when a state changes that the functions read.
use std::collections::BTreeMap;
use std::time::Duration;

use boa_engine::object::builtins::JsFunction;
use boa_engine::object::{JsObject, ObjectInitializer};
use boa_engine::property::Attribute;
use boa_engine::{Context, JsError, JsString, JsValue, NativeFunction, js_string};

use crate::host::HostStateHandle;
use crate::types::{FOCUSED_EVENT, HOVERED_EVENT, PRESSED_EVENT};

pub(crate) const PRESSED: u8 = 1;
pub(crate) const FOCUSED: u8 = 2;
pub(crate) const HOVERED: u8 = 4;
/// The press was long, so its end does not count as a click.
const LONG: u8 = 8;

/// The instance and the path of a `Pressable`.
type Key = (u64, String);
/// The milliseconds until a press is long, and what it calls then.
type LongPress = (f64, JsFunction);
/// Where the pointer is in the window and in the `Pressable`. Zeros for a key.
type Point = [f64; 4];

/// The point the host sent with an event.
fn point(payload: Option<&JsValue>, context: &mut Context) -> Result<Point, JsError> {
    let mut point = Point::default();
    if let Some(payload) = payload.and_then(JsValue::as_object) {
        for (value, name) in point.iter_mut().zip(["x", "y", "localX", "localY"]) {
            let sent = payload.get(JsString::from(name), context)?;
            *value = sent.as_number().unwrap_or_default();
        }
    }
    Ok(point)
}

/// What React Native passes to the handlers.
fn press_event([x, y, local_x, local_y]: Point, context: &mut Context) -> JsValue {
    let now = std::time::SystemTime::UNIX_EPOCH.elapsed();
    let now = now.unwrap_or_default().as_millis() as f64;
    let mut native = ObjectInitializer::new(context);
    for (name, value) in [
        ("pageX", x),
        ("pageY", y),
        ("clientX", x),
        ("clientY", y),
        ("locationX", local_x),
        ("locationY", local_y),
        ("timestamp", now),
    ] {
        native.property(JsString::from(name), value, Attribute::all());
    }
    let native = native.build();
    let mut event = ObjectInitializer::new(context);
    event.property(js_string!("nativeEvent"), native, Attribute::all());
    // Only the innermost control hears of a press, and the host does nothing else with it.
    for name in ["preventDefault", "stopPropagation", "persist"] {
        let nothing = NativeFunction::from_copy_closure(|_, _, _| Ok(JsValue::undefined()));
        event.function(nothing, JsString::from(name), 0);
    }
    event.build().into()
}

/// The name, the event, and the handlers a plugin may set for the start and the end of each state.
const STATES: [(u8, &str, &str, [&str; 2]); 3] = [
    (
        PRESSED,
        "pressed",
        PRESSED_EVENT,
        ["onPressIn", "onPressOut"],
    ),
    (FOCUSED, "focused", FOCUSED_EVENT, ["onFocus", "onBlur"]),
    (
        HOVERED,
        "hovered",
        HOVERED_EVENT,
        ["onHoverIn", "onHoverOut"],
    ),
];

/// The argument of such a function with the `active` states on.
pub(crate) fn argument(
    props: &JsObject,
    active: u8,
    context: &mut Context,
) -> Result<JsValue, JsError> {
    let disabled = props.get(js_string!("disabled"), context)?.to_boolean();
    let mut getters = Vec::new();
    for (state, name, ..) in STATES {
        let read = NativeFunction::from_copy_closure_with_captures(
            |_, _, (state, on): &(u8, bool), context| {
                HostStateHandle::get(context)?.0.borrow_mut().press_reads |= *state;
                Ok(JsValue::from(*on))
            },
            (state, active & state != 0),
        );
        getters.push((name, read.to_js_function(context.realm())));
    }
    let mut argument = ObjectInitializer::new(context);
    for (name, getter) in getters {
        argument.accessor(JsString::from(name), Some(getter), None, Attribute::all());
    }
    Ok(argument
        .property(js_string!("disabled"), disabled, Attribute::all())
        .build()
        .into())
}

/// The states read since the last call.
pub(crate) fn take_reads(context: &Context) -> Result<u8, JsError> {
    let host = HostStateHandle::get(context)?;
    let reads = std::mem::take(&mut host.0.borrow_mut().press_reads);
    Ok(reads)
}

/// The states the `Pressable` at `path` is in.
pub(crate) fn current(instance_id: u64, path: &str, context: &Context) -> Result<u8, JsError> {
    let host = HostStateHandle::get(context)?;
    let mut host = host.0.borrow_mut();
    let key = (instance_id, path.to_owned());
    let states = host.press_states.get(&key).copied().unwrap_or_default();
    if states != 0
        && let Some(rendering) = &mut host.rendering
    {
        rendering.pressables.insert(key.1);
    }
    Ok(states)
}

/// Waits for the press at `key` to become a long one.
fn begin_long_press(
    key: &Key,
    (wait, handler): &LongPress,
    point: Point,
    context: &mut Context,
) -> Result<(), JsError> {
    let host = HostStateHandle::get(context)?;
    let timer = {
        let mut host = host.0.borrow_mut();
        let timer = host.allocate_event_handler_id();
        host.long_presses
            .insert(key.clone(), (timer, handler.clone()));
        timer
    };
    let fire = NativeFunction::from_copy_closure_with_captures(
        |_, _, (key, timer, point): &(Key, u64, Point), context| {
            let host = HostStateHandle::get(context)?;
            let handler = {
                let mut host = host.0.borrow_mut();
                // The press ended, and another may have begun.
                if host.long_presses.get(key).is_none_or(|(id, _)| id != timer) {
                    return Ok(JsValue::undefined());
                }
                *host.press_states.entry(key.clone()).or_default() |= LONG;
                host.long_presses.remove(key)
            };
            match handler {
                Some((_, handler)) => {
                    let event = press_event(*point, context);
                    handler.call(&JsValue::undefined(), &[event], context)
                }
                None => Ok(JsValue::undefined()),
            }
        },
        (key.clone(), timer, point),
    );
    let fire = fire.to_js_function(context.realm());
    let wait = Duration::from_millis(wait.min(f64::from(i32::MAX)) as u64);
    crate::timers::once(context, wait, fire);
    Ok(())
}

/// An `onPress` that takes the point the host sends, and leaves out the end of a long press.
fn on_press(key: Key, handler: JsFunction, context: &Context) -> JsFunction {
    NativeFunction::from_copy_closure_with_captures(
        |_, args, (key, handler): &(Key, JsFunction), context| {
            let host = HostStateHandle::get(context)?;
            if let Some(states) = host.0.borrow_mut().press_states.get_mut(key)
                && *states & LONG != 0
            {
                *states &= !LONG;
                return Ok(JsValue::undefined());
            }
            let point = point(args.first(), context)?;
            let event = press_event(point, context);
            handler.call(&JsValue::undefined(), &[event], context)
        },
        (key, handler),
    )
    .to_js_function(context.realm())
}

/// Registers the events of the states, if it is drawn from the `live` ones or is in some, and of
/// the handlers the plugin set. All states are kept, as drawing it again may read others.
/// `long_press` comes with the milliseconds a press takes to be long.
#[allow(clippy::too_many_arguments)]
pub(crate) fn listen(
    instance_id: u64,
    path: &str,
    live: u8,
    current: u8,
    long_press: Option<LongPress>,
    events: &mut BTreeMap<String, u64>,
    event_handlers: &mut BTreeMap<u64, JsFunction>,
    context: &mut Context,
) -> Result<(), JsError> {
    let key = (instance_id, path.to_owned());
    if let Some((_, handler)) = &long_press {
        let host = HostStateHandle::get(context)?;
        // The press that goes on calls what the plugin passed last.
        if let Some(waiting) = host.0.borrow_mut().long_presses.get_mut(&key) {
            waiting.1 = handler.clone();
        }
    }
    let press = events.get("onPress");
    if let Some(press) = press.and_then(|id| event_handlers.get_mut(id)) {
        *press = on_press(key.clone(), press.clone(), context);
    }
    for (state, _, event, names) in STATES {
        let long_press = long_press.clone().filter(|_| state == PRESSED);
        let [start, end] = names.map(|name| {
            let id = events.remove(name)?;
            event_handlers.remove(&id)
        });
        if live | current & !LONG == 0 && start.is_none() && end.is_none() && long_press.is_none() {
            continue;
        }
        let changed = NativeFunction::from_copy_closure_with_captures(
            |_,
             args,
             captures: &(
                Key,
                [u8; 2],
                Option<JsFunction>,
                Option<JsFunction>,
                Option<LongPress>,
            ),
             context| {
                let (key, [state, live], start, end, long_press) = captures;
                let point = point(args.first(), context)?;
                let on = match args.first().and_then(JsValue::as_object) {
                    Some(payload) => payload.get(js_string!("on"), context)?.to_boolean(),
                    None => args.first().is_some_and(JsValue::to_boolean),
                };
                let host = HostStateHandle::get(context)?;
                {
                    let mut host = host.0.borrow_mut();
                    let states = host.press_states.entry(key.clone()).or_default();
                    let before = *states;
                    *states = if on { before | state } else { before & !state };
                    if *states == before {
                        return Ok(JsValue::undefined());
                    }
                    if *state == PRESSED {
                        if on {
                            *states &= !LONG;
                        }
                        host.long_presses.remove(key);
                    }
                    if state & live != 0 {
                        host.dirty_instances.insert(key.0);
                    }
                }
                // A key has pressed it already when it goes down.
                let pointer = args.first().is_some_and(JsValue::is_object);
                if on
                    && pointer
                    && let Some(long_press) = long_press
                {
                    begin_long_press(key, long_press, point, context)?;
                }
                match if on { start } else { end } {
                    Some(handler) => {
                        let event = press_event(point, context);
                        handler.call(&JsValue::undefined(), &[event], context)
                    }
                    None => Ok(JsValue::undefined()),
                }
            },
            (key.clone(), [state, live], start, end, long_press),
        );
        let changed = changed.to_js_function(context.realm());
        let id =
            crate::render::register_event_handler(instance_id, changed, context, event_handlers)?;
        events.insert(event.to_owned(), id);
    }
    Ok(())
}
