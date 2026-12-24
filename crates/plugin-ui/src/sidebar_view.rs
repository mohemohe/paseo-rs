//! `client.addSidebarView` and `client.sidebarView`: a plugin's view in place of the sidebar's
//! workspace list.
use boa_engine::object::JsObject;
use boa_engine::property::PropertyKey;
use boa_engine::{Context, JsResult, JsString, JsValue, NativeFunction, js_string};
use serde::{Deserialize, Serialize};

use crate::host::{
    ComponentRegistration, HostStateHandle, Registration, RegistrationKind, component_function,
    emit_console, ensure_unique_contribution, entity_exports, plugin_error, plugin_text,
    registration_remover, type_error,
};
use crate::types::{ConsoleStream, PanelRenderInput, PluginUiEvent, emit_event};

/// The selection that shows the workspace list.
const DEFAULT: &str = "default";

/// A view that can stand in for the sidebar's workspace list.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginSidebarView {
    pub id: String,
    pub title: String,
}

pub(crate) fn add_sidebar_view(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("addSidebarView expects a registration object"))?;
    let kind = RegistrationKind::SidebarView;
    let id = kind.id(&source, context)?;
    let state = HostStateHandle::get(context)?;
    ensure_unique_contribution(&state.0.borrow(), kind, &id)?;
    let component = source.get(js_string!("Component"), context)?;
    let component =
        component_function(&component, context)?.ok_or_else(|| kind.not_a_component(&id))?;
    let title = source.get(js_string!("title"), context)?;
    let title = plugin_text(&title, context)?.ok_or_else(|| {
        plugin_error("Plugin label must be a non-empty string or a translation message")
    })?;
    let mut state = state.0.borrow_mut();
    let registration_id = state.allocate_registration_id();
    state.sidebar_views.insert(
        registration_id,
        ComponentRegistration {
            registration_id,
            metadata: PluginSidebarView { id, title },
            component,
        },
    );
    state
        .registrations
        .insert(registration_id, Registration { kind, source });
    state.publish_contributions();
    drop(state);
    Ok(registration_remover(registration_id, context))
}

type Native = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;

/// `client.sidebarView`.
pub(crate) fn create(context: &mut Context) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let plugin_id = JsString::from(state.0.borrow().plugin_id.as_str());
    let entities = entity_exports(context)?;
    let source = boa_engine::Source::from_bytes(include_str!("sidebar_view.js"));
    let create = context.eval(source)?;
    let create = create.as_callable().expect("sidebar_view.js is a function");
    let mut args = vec![plugin_id.into(), entities.into()];
    let natives: [Native; 4] = [is_registered, is_stopped, emit, warn];
    args.extend(natives.map(|native| {
        let native = NativeFunction::from_copy_closure(native);
        JsValue::from(native.to_js_function(context.realm()))
    }));
    let exports = create.call(&JsValue::undefined(), &args, context)?;
    let exports = exports.as_object().expect("sidebar_view.js returns one");
    state.0.borrow_mut().sidebar_view_exports = Some(exports.clone());
    exports.get(js_string!("controller"), context)
}

fn call_export(name: JsString, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let exports = state.0.borrow().sidebar_view_exports.clone();
    let Some(exports) = exports else {
        return Ok(JsValue::undefined());
    };
    let function = exports.get(PropertyKey::from(name), context)?;
    let function = function.as_callable().expect("an exported function");
    function.call(&JsValue::undefined(), args, context)
}

/// Tells the plugin what the sidebar shows: `<plugin>/<view>`, or nothing for the default.
pub(crate) fn publish(selection: Option<&str>, context: &mut Context) -> JsResult<()> {
    let selection = JsString::from(selection.unwrap_or(DEFAULT));
    call_export(js_string!("publish"), &[selection.into()], context)?;
    Ok(())
}

/// Adds what only a sidebar view gets to its props.
pub(crate) fn extend_props(
    props: &JsObject,
    input: &PanelRenderInput,
    context: &mut Context,
) -> JsResult<()> {
    let agent_id = input.agent_id.as_deref().unwrap_or_default();
    let args = [&input.shown_host_id, &input.workspace_id, agent_id]
        .map(|id| JsValue::from(JsString::from(id)));
    let own = call_export(js_string!("props"), &args, context)?;
    let own = own.as_object().expect("the props of a sidebar view");
    for name in ["active", "navigation", "dismiss"] {
        let name = JsString::from(name);
        let value = own.get(name.clone(), context)?;
        props.create_data_property_or_throw(name, value, context)?;
    }
    Ok(())
}

fn text(args: &[JsValue], index: usize) -> Option<String> {
    let text = args.get(index)?.as_string()?;
    Some(text.to_std_string_escaped())
}

fn is_registered(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = text(args, 0);
    let state = HostStateHandle::get(context)?;
    let state = state.0.borrow();
    let mut views = state.sidebar_views.values();
    let known = views.any(|view| Some(&view.metadata.id) == id.as_ref());
    Ok(known.into())
}

fn is_stopped(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok((!HostStateHandle::get(context)?.0.borrow().active).into())
}

fn emit(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = text(args, 1)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| type_error("the reference has no id"))?;
    let server_id = text(args, 2);
    let event = match text(args, 0).as_deref() {
        Some("select") => PluginUiEvent::SidebarViewSelected {
            selection: (id != DEFAULT).then_some(id),
        },
        Some("workspace") => PluginUiEvent::OpenWorkspaceRequested {
            workspace_id: id,
            server_id,
            focus_host: false,
        },
        Some("agent") => PluginUiEvent::OpenAgentRequested {
            agent_id: id,
            server_id,
            focus_host: false,
        },
        Some("terminal") => PluginUiEvent::OpenTerminalRequested {
            terminal_id: id,
            workspace_id: text(args, 3).unwrap_or_default(),
            server_id,
        },
        Some("project") => PluginUiEvent::OpenProjectRequested {
            project_id: id,
            server_id,
        },
        _ => PluginUiEvent::OpenUnavailable { entity: id },
    };
    let state = HostStateHandle::get(context)?;
    emit_event(&state.0.borrow().shared, event);
    Ok(JsValue::undefined())
}

fn warn(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    emit_console(args, ConsoleStream::Stderr, context)
}
