//! What a `Pressable` tells its function `style` and `children` about, and the events that keep it
//! up to date. The host draws a color that changes under the pointer on its own. What else changes
//! is drawn again when a state changes that the functions read.
use std::collections::BTreeMap;

use boa_engine::object::builtins::JsFunction;
use boa_engine::object::{JsObject, ObjectInitializer};
use boa_engine::property::Attribute;
use boa_engine::{Context, JsError, JsString, JsValue, NativeFunction, js_string};

use crate::host::HostStateHandle;
use crate::types::{FOCUSED_EVENT, HOVERED_EVENT, PRESSED_EVENT};

pub(crate) const PRESSED: u8 = 1;
pub(crate) const FOCUSED: u8 = 2;
pub(crate) const HOVERED: u8 = 4;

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

/// Registers the events of the states, if it is drawn from the `live` ones or is in some, and of
/// the handlers the plugin set. All states are kept, as drawing it again may read others.
pub(crate) fn listen(
    instance_id: u64,
    path: &str,
    live: u8,
    current: u8,
    events: &mut BTreeMap<String, u64>,
    event_handlers: &mut BTreeMap<u64, JsFunction>,
    context: &mut Context,
) -> Result<(), JsError> {
    for (state, _, event, names) in STATES {
        let [start, end] = names.map(|name| {
            let id = events.remove(name)?;
            event_handlers.remove(&id)
        });
        let kept = live | current != 0;
        if !kept && start.is_none() && end.is_none() {
            continue;
        }
        let changed = NativeFunction::from_copy_closure_with_captures(
            |_,
             args,
             captures: &(
                (u64, String),
                [u8; 2],
                Option<JsFunction>,
                Option<JsFunction>,
            ),
             context| {
                let (key, [state, live], start, end) = captures;
                let on = args.first().is_some_and(JsValue::to_boolean);
                if *state != 0 {
                    let host = HostStateHandle::get(context)?;
                    let mut host = host.0.borrow_mut();
                    let states = host.press_states.entry(key.clone()).or_default();
                    let before = *states;
                    *states = if on { before | state } else { before & !state };
                    if *states != before && state & live != 0 {
                        host.dirty_instances.insert(key.0);
                    }
                }
                match if on { start } else { end } {
                    Some(handler) => handler.call(&JsValue::undefined(), &[], context),
                    None => Ok(JsValue::undefined()),
                }
            },
            (
                (instance_id, path.to_owned()),
                [if kept { state } else { 0 }, live],
                start,
                end,
            ),
        );
        let changed = changed.to_js_function(context.realm());
        let id =
            crate::render::register_event_handler(instance_id, changed, context, event_handlers)?;
        events.insert(event.to_owned(), id);
    }
    Ok(())
}
