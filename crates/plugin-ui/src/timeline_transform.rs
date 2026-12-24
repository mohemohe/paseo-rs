//! `client.addTimelineTransformer`: a plugin's own items in place of a built-in timeline item.
use boa_engine::object::JsObject;
use boa_engine::object::builtins::JsFunction;
use boa_engine::{Context, JsResult, JsString, JsValue, js_string};
use serde::{Deserialize, Serialize};

use crate::host::{
    HostStateHandle, Registration, RegistrationKind, emit_console, ensure_unique_contribution,
    plugin_error, registration_remover, type_error, warn_skipped,
};
use crate::types::ConsoleStream;

const ITEM_TYPES: [&str; 8] = [
    "user_message",
    "assistant_message",
    "reasoning",
    "tool_call",
    "todo",
    "notification",
    "error",
    "compaction",
];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TimelineTransformerContribution {
    /// Differs between registrations, also those of a plugin that started again.
    pub key: String,
    pub item_type: String,
}

/// A timeline item as plugins read it.
#[derive(Clone, Debug, PartialEq)]
pub struct TimelineTransformInput {
    /// Has a `type`, like the protocol's timeline items.
    pub item: serde_json::Value,
    pub streaming: bool,
}

/// What a plugin draws instead of the item.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TransformedTimelineItem {
    #[serde(default)]
    pub id: Option<String>,
    pub kind: String,
    pub version: serde_json::Number,
    pub data: serde_json::Value,
}

pub(crate) struct TimelineTransformer {
    pub id: String,
    pub metadata: TimelineTransformerContribution,
    pub transform: JsFunction,
}

pub(crate) fn add_timeline_transformer(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("addTimelineTransformer expects a registration object"))?;
    let kind = RegistrationKind::TimelineTransformer;
    let id = kind.id(&source, context)?;
    let subject = kind.subject(&id);
    let state = HostStateHandle::get(context)?;
    ensure_unique_contribution(&state.0.borrow(), kind, &id)?;
    let query = source.get(js_string!("query"), context)?.as_object();
    let item_type = match query {
        Some(query) => query.get(js_string!("itemType"), context)?,
        None => JsValue::undefined(),
    };
    let item_type = item_type
        .as_string()
        .map(|item_type| item_type.to_std_string_escaped())
        .ok_or_else(|| plugin_error(format!("{subject} has no item type")))?;
    if !ITEM_TYPES.contains(&item_type.as_str()) {
        let what = format!("timeline transformer {id}: unsupported item type \"{item_type}\"");
        warn_skipped(&what, context)?;
        return Ok(crate::shortcuts::nothing_registered(context));
    }
    let transform = source
        .get(js_string!("transform"), context)?
        .as_object()
        .and_then(JsFunction::from_object)
        .ok_or_else(|| plugin_error(format!("{subject} has no transform")))?;
    let registration_id = {
        let mut state = state.0.borrow_mut();
        let registration_id = state.allocate_registration_id();
        let key = format!("{}-{registration_id}", state.runtime_generation);
        let transformer = TimelineTransformer {
            id,
            metadata: TimelineTransformerContribution { key, item_type },
            transform,
        };
        state
            .timeline_transformers
            .insert(registration_id, transformer);
        state
            .registrations
            .insert(registration_id, Registration { kind, source });
        state.publish_contributions();
        registration_id
    };
    Ok(registration_remover(registration_id, context))
}

/// What the first transformer that wants `input` makes of it, or `None` when it stays as it is.
pub(crate) fn transform(
    input: &TimelineTransformInput,
    context: &mut Context,
) -> JsResult<Option<Vec<TransformedTimelineItem>>> {
    let state = HostStateHandle::get(context)?;
    let item_type = input.item.get("type").and_then(serde_json::Value::as_str);
    let transformers: Vec<_> = state
        .0
        .borrow()
        .timeline_transformers
        .values()
        .filter(|transformer| Some(transformer.metadata.item_type.as_str()) == item_type)
        .map(|transformer| (transformer.id.clone(), transformer.transform.clone()))
        .collect();
    if transformers.is_empty() {
        return Ok(None);
    }
    let project = projector(&state, context)?;
    let item = JsValue::from(JsString::from(input.item.to_string()));
    let phase = JsValue::from(if input.streaming {
        js_string!("streaming")
    } else {
        js_string!("complete")
    });
    for (id, transform) in transformers {
        let args = [transform.into(), item.clone(), phase.clone()];
        let output = project
            .call(&JsValue::undefined(), &args, context)
            .and_then(|output| {
                let Some(output) = output.as_string() else {
                    return Ok(None);
                };
                serde_json::from_str(&output.to_std_string_escaped())
                    .map(Some)
                    .map_err(|error| plugin_error(error.to_string()))
            });
        match output {
            Ok(None) => {}
            Ok(output) => return Ok(output),
            Err(error) => {
                let failure = format!(
                    "[Plugins] Timeline transformer failed: {id} {}",
                    crate::runtime::describe_js_error(&error)
                );
                let failure = JsString::from(failure).into();
                emit_console(&[failure], ConsoleStream::Stderr, context)?;
            }
        }
    }
    Ok(None)
}

/// The function of `timeline_transform.js`, one per runtime.
fn projector(state: &HostStateHandle, context: &mut Context) -> JsResult<JsObject> {
    if let Some(project) = state.0.borrow().timeline_projector.clone() {
        return Ok(project);
    }
    let source = include_str!("timeline_transform.js");
    let project = context
        .eval(boa_engine::Source::from_bytes(source))?
        .as_callable()
        .ok_or_else(|| type_error("invalid timeline projector"))?;
    state.0.borrow_mut().timeline_projector = Some(project.clone());
    Ok(project)
}
