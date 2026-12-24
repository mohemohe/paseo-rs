//! `HtmlFrame` (`html_frame.js`) and the messages between its page, which the host shows, and the
//! plugin.
use boa_engine::object::builtins::JsFunction;
use boa_engine::{Context, JsError, JsResult, JsString, JsValue, NativeFunction, Source};

use crate::host::{
    HostStateHandle, jsx_create_element, type_error, use_effect, use_layout_effect, use_ref,
    use_state,
};
use crate::types::{HtmlFrameEvent, PluginUiEvent, emit_event};

pub(crate) fn component(context: &mut Context) -> JsResult<JsValue> {
    type Native = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;
    let natives = [
        use_state as Native,
        use_ref,
        use_effect,
        use_layout_effect,
        jsx_create_element,
        post,
        listen,
        byte_length,
    ]
    .map(|native| {
        NativeFunction::from_copy_closure(native)
            .to_js_function(context.realm())
            .into()
    });
    context
        .eval(Source::from_bytes(include_str!("html_frame.js")))?
        .as_callable()
        .ok_or_else(|| type_error("invalid HTML frame factory"))?
        .call(&JsValue::undefined(), &natives, context)
}

fn text(args: &[JsValue], index: usize) -> String {
    let text = args.get(index).and_then(JsValue::as_string);
    text.map(|text| text.to_std_string_lossy())
        .unwrap_or_default()
}

fn byte_length(_: &JsValue, args: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::from(text(args, 0).len() as f64))
}

/// Sends a message to the page of a frame.
fn post(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (frame, text) = (text(args, 0), text(args, 1));
    let state = HostStateHandle::get(context)?;
    let event = PluginUiEvent::HtmlFramePost { frame, text };
    emit_event(&state.0.borrow().shared, event);
    Ok(JsValue::undefined())
}

/// Sets what takes the events of a frame, until it is unmounted.
fn listen(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let listener = args.get(1).and_then(JsValue::as_object);
    let frames = &mut state.0.borrow_mut().html_frames;
    match listener.and_then(JsFunction::from_object) {
        Some(listener) => frames.insert(text(args, 0), listener),
        None => frames.remove(&text(args, 0)),
    };
    Ok(JsValue::undefined())
}

/// Gives a frame what became of its page. A frame that is gone does not take it.
pub(crate) fn dispatch(
    frame: &str,
    event: HtmlFrameEvent,
    context: &mut Context,
) -> Result<(), JsError> {
    let state = HostStateHandle::get(context)?;
    let Some(listener) = state.0.borrow().html_frames.get(frame).cloned() else {
        return Ok(());
    };
    let (kind, text) = match event {
        HtmlFrameEvent::Message(text) => ("message", JsString::from(text).into()),
        HtmlFrameEvent::Oversize => ("oversize", JsValue::undefined()),
        HtmlFrameEvent::Unloaded => ("unload", JsValue::undefined()),
    };
    let args = [JsString::from(kind).into(), text];
    listener.call(&JsValue::undefined(), &args, context)?;
    Ok(())
}
