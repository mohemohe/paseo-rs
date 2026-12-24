//! A plugin's actions and the keys that run them: `addAction`, `addKeybinding`, and the hooks with
//! which a mounted component takes an action before its `run` (upstream `plugins/shortcuts`).
use boa_engine::object::builtins::JsFunction;
use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, NativeFunction, js_string};

use crate::host::{
    HostStateHandle, Registration, RegistrationKind, optional_function, parse_icon, plugin_error,
    registration_remover, type_error, warn_skipped,
};
use crate::types::{ActionContribution, KeybindingContribution, SurfaceShortcuts};

pub(crate) struct ActionRegistration {
    pub metadata: ActionContribution,
    pub run: Option<JsFunction>,
}

/// The scopes and handlers one component listed in its last render.
#[derive(Default)]
pub(crate) struct MountedShortcuts {
    /// Each with the order it became active in; the last one is the innermost.
    scopes: Vec<(u64, String)>,
    handlers: Vec<MountedHandler>,
    /// How many dialogs are around what is being rendered, and around the innermost one's content.
    dialogs: usize,
    top_dialog: usize,
}

struct MountedHandler {
    action: String,
    handler: JsFunction,
    /// The order of its scope, or 0 for the surface itself.
    scope: u64,
}

impl MountedShortcuts {
    /// An open dialog is being rendered: what it covers answers to no key.
    pub fn enter_dialog(&mut self) {
        self.dialogs += 1;
        if self.dialogs >= self.top_dialog {
            self.top_dialog = self.dialogs;
            self.scopes.clear();
            self.handlers.clear();
        }
    }

    pub fn leave_dialog(&mut self) {
        self.dialogs -= 1;
    }

    /// Orders scopes and handlers, and drops handlers whose scope is not active.
    pub fn settle(&mut self) {
        let scopes = &mut self.scopes;
        scopes.sort_by_key(|(order, _)| *order);
        self.handlers
            .retain(|entry| entry.scope == 0 || scopes.iter().any(|scope| scope.0 == entry.scope));
        self.handlers
            .sort_by_key(|entry| std::cmp::Reverse(entry.scope));
    }

    pub fn surface(&self) -> SurfaceShortcuts {
        let mut handlers: Vec<_> = self.handlers.iter().map(|h| h.action.clone()).collect();
        handlers.sort();
        handlers.dedup();
        SurfaceShortcuts {
            scopes: self.scopes.iter().map(|(_, name)| name.clone()).collect(),
            handlers,
            modal: self.top_dialog > 0,
        }
    }

    pub fn handlers_of(&self, action: &str) -> impl Iterator<Item = JsFunction> {
        let handlers = self.handlers.iter();
        handlers
            .filter(move |entry| entry.action == action)
            .map(|entry| entry.handler.clone())
    }
}

/// Upstream `requireBareId`: a dotted lowercase id such as `open` or `decision.next`.
fn bare_id(value: &JsValue, label: &str) -> JsResult<String> {
    let id = value.as_string().map(|id| id.to_std_string_escaped());
    let id = id.unwrap_or_default().trim().to_owned();
    let part = |part: &str| {
        let mut bytes = part.bytes();
        !part.is_empty() && bytes.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    };
    if id.starts_with(|first: char| first.is_ascii_lowercase()) && id.split('.').all(part) {
        return Ok(id);
    }
    Err(plugin_error(format!(
        "Invalid {label}: {} (expected a lowercase id like \"list.next\")",
        value.display()
    )))
}

/// Whether `combo` is one or more key presses as upstream's `parseChordString` takes them.
fn valid_combo(combo: &str) -> bool {
    const NAMED: [&str; 15] = [
        "Digit",
        "Space",
        "Enter",
        "Backspace",
        "Escape",
        "ArrowLeft",
        "ArrowRight",
        "ArrowUp",
        "ArrowDown",
        "Tab",
        "Delete",
        "Home",
        "End",
        "PageUp",
        "PageDown",
    ];
    let key = |key: &str| {
        let mut chars = key.chars();
        match (chars.next(), chars.next()) {
            (Some(only), None) => {
                only.is_ascii_uppercase() || only.is_ascii_digit() || "-=\\[];',.`/?".contains(only)
            }
            _ => {
                NAMED.contains(&key)
                    || key == "Insert"
                    || (1..=12).any(|number| key == format!("F{number}"))
            }
        }
    };
    combo.split(' ').all(|press| {
        let modifier = |part: &&str| matches!(*part, "Cmd" | "Ctrl" | "Alt" | "Shift" | "Mod");
        let mut keys = press.split('+').filter(|part| !modifier(part));
        keys.next().is_some_and(key) && keys.next().is_none()
    })
}

/// What naming an action of this plugin finds.
pub(crate) enum KnownAction {
    Registered(String),
    /// Its context is one this version does not know, so what names it is left out too.
    Skipped(String),
}

pub(crate) fn known_action(value: &JsValue, context: &mut Context) -> JsResult<KnownAction> {
    let action = value.as_string().map(|id| id.to_std_string_escaped());
    let action = action.unwrap_or_default().trim().to_owned();
    let handle = HostStateHandle::get(context)?;
    let state = handle.0.borrow();
    if state.skipped_actions.values().any(|id| *id == action) {
        return Ok(KnownAction::Skipped(action));
    }
    if state
        .actions
        .values()
        .any(|entry| entry.metadata.id == action)
    {
        return Ok(KnownAction::Registered(action));
    }
    Err(boa_engine::JsNativeError::error()
        .with_message(format!(
            "Unknown action {}: add it with client.addAction first",
            value.display()
        ))
        .into())
}

pub(crate) fn nothing_registered(context: &mut Context) -> JsValue {
    NativeFunction::from_copy_closure(|_, _, _| Ok(JsValue::undefined()))
        .to_js_function(context.realm())
        .into()
}

pub(crate) fn add_action(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let source = args.first().and_then(JsValue::as_object);
    let source = source.ok_or_else(|| plugin_error("addAction expects a registration object"))?;
    let id = bare_id(&source.get(js_string!("id"), context)?, "action id")?;
    let handle = HostStateHandle::get(context)?;
    {
        let state = handle.0.borrow();
        let mut known = state.actions.values().map(|action| &action.metadata.id);
        if known.any(|known| *known == id) || state.skipped_actions.values().any(|old| *old == id) {
            return Err(plugin_error(format!("Duplicate action: {id}")));
        }
    }
    let title = RegistrationKind::Action.title(&id, &source, context)?;
    let kind = source.get(js_string!("context"), context)?;
    let Some(kind) = kind.as_string().map(|kind| kind.to_std_string_escaped()) else {
        return Err(plugin_error(format!("Action {id} has invalid context")));
    };
    let skipped = !matches!(kind.as_str(), "global" | "workspace" | "agent");
    let run = if skipped {
        warn_skipped(
            &format!("action {id}: unsupported context \"{kind}\""),
            context,
        )?;
        None
    } else {
        optional_function(&source, "run", context)
            .map_err(|_| plugin_error(format!("Action {id} run must be a function")))?
    };
    let icon = if skipped {
        None
    } else {
        parse_icon(&source, context)?
    };
    let registration_id = {
        let mut state = handle.0.borrow_mut();
        let registration_id = state.allocate_registration_id();
        if skipped {
            state.skipped_actions.insert(registration_id, id);
        } else {
            let metadata = ActionContribution {
                id,
                title,
                icon,
                context: kind,
                runs: run.is_some(),
            };
            let action = ActionRegistration { metadata, run };
            state.actions.insert(registration_id, action);
        }
        let kind = RegistrationKind::Action;
        let registration = Registration { kind, source };
        state.registrations.insert(registration_id, registration);
        state.publish_contributions();
        registration_id
    };
    Ok(registration_remover(registration_id, context))
}

pub(crate) fn add_keybinding(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let source = args.first().and_then(JsValue::as_object);
    let source =
        source.ok_or_else(|| plugin_error("addKeybinding expects a registration object"))?;
    let action = source.get(js_string!("action"), context)?;
    let action = match known_action(&action, context)? {
        KnownAction::Registered(action) => action,
        KnownAction::Skipped(action) => {
            warn_skipped(
                &format!("keybinding for skipped action \"{action}\""),
                context,
            )?;
            return Ok(nothing_registered(context));
        }
    };
    let named = source.get(js_string!("id"), context)?;
    let id = if named.is_undefined() {
        action.clone()
    } else {
        bare_id(&named, "keybinding id")?
    };
    let handle = HostStateHandle::get(context)?;
    let taken = {
        let state = handle.0.borrow();
        state.keybindings.values().any(|binding| binding.id == id)
    };
    if taken {
        return Err(plugin_error(if named.is_undefined() {
            format!(
                "Keybinding for {action} needs its own id: \
                 the action's first keybinding already uses \"{action}\""
            )
        } else {
            format!("Duplicate keybinding: {id}")
        }));
    }
    let combo = source.get(js_string!("combo"), context)?;
    let combo = combo
        .as_string()
        .map(|combo| combo.to_std_string_escaped().trim().to_owned())
        .filter(|combo| valid_combo(combo))
        .ok_or_else(|| {
            plugin_error(format!(
                "Invalid combo for keybinding {id}: {}",
                combo.display()
            ))
        })?;
    let when = source.get(js_string!("when"), context)?;
    let scope = if when.is_undefined() {
        None
    } else {
        let when = when.as_object().filter(|when| !when.is_array());
        let when =
            when.ok_or_else(|| plugin_error(format!("Keybinding {id}: when supports only scope")))?;
        let mut unknown = Vec::new();
        for key in when.own_property_keys(context)? {
            let key = key.to_string();
            if key != "scope" {
                unknown.push(key);
            }
        }
        if !unknown.is_empty() {
            warn_skipped(
                &format!(
                    "keybinding {id}: unsupported when predicate keys ({})",
                    unknown.join(", ")
                ),
                context,
            )?;
            return Ok(nothing_registered(context));
        }
        let scope = when.get(js_string!("scope"), context)?;
        if scope.is_undefined() {
            None
        } else {
            Some(bare_id(&scope, &format!("keybinding {id} scope"))?)
        }
    };
    let registration_id = {
        let mut state = handle.0.borrow_mut();
        let registration_id = state.allocate_registration_id();
        let binding = KeybindingContribution {
            id,
            action,
            combo,
            scope,
        };
        state.keybindings.insert(registration_id, binding);
        let kind = RegistrationKind::Keybinding;
        let registration = Registration { kind, source };
        state.registrations.insert(registration_id, registration);
        state.publish_contributions();
        registration_id
    };
    Ok(registration_remover(registration_id, context))
}

fn list(
    context: &Context,
    hook: &str,
    add: impl FnOnce(&mut MountedShortcuts),
) -> JsResult<JsValue> {
    let handle = HostStateHandle::get(context)?;
    let mut state = handle.0.borrow_mut();
    let rendering = state.rendering.as_mut();
    let rendering =
        rendering.ok_or_else(|| type_error(format!("{hook} requires an active render")))?;
    if rendering.shortcuts.dialogs >= rendering.shortcuts.top_dialog {
        add(&mut rendering.shortcuts);
    }
    Ok(JsValue::undefined())
}

fn order(value: Option<&JsValue>) -> u64 {
    value.and_then(JsValue::as_number).unwrap_or_default() as u64
}

fn activate_scope(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let undefined = JsValue::undefined();
    let name = bare_id(args.first().unwrap_or(&undefined), "action scope name")?;
    let order = order(args.get(1));
    list(context, "useActionScope", |shortcuts| {
        if order != 0 {
            shortcuts.scopes.push((order, name));
        }
    })
}

fn handle_action(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let undefined = JsValue::undefined();
    let action = known_action(args.first().unwrap_or(&undefined), context)?;
    let handler = args.get(1).and_then(JsValue::as_function);
    let handler = handler.ok_or_else(|| type_error("useActionHandler requires a handler"))?;
    let enabled = args.get(2).is_some_and(JsValue::to_boolean);
    let scope = order(args.get(3));
    list(context, "useActionHandler", |shortcuts| {
        if let KnownAction::Registered(action) = action
            && enabled
        {
            shortcuts.handlers.push(MountedHandler {
                action,
                handler,
                scope,
            });
        }
    })
}

/// The module exports of `shortcuts.js`.
pub(crate) fn exports(use_ref: JsValue, context: &mut Context) -> JsResult<JsObject> {
    let native = |function: fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>| {
        let function = NativeFunction::from_copy_closure(function);
        JsValue::from(function.to_js_function(context.realm()))
    };
    let natives = [use_ref, native(activate_scope), native(handle_action)];
    context
        .eval(boa_engine::Source::from_bytes(include_str!("shortcuts.js")))?
        .as_callable()
        .ok_or_else(|| type_error("invalid shortcut hooks"))?
        .call(&JsValue::undefined(), &natives, context)?
        .as_object()
        .ok_or_else(|| type_error("invalid shortcut hooks"))
}

/// Upstream `isDeclined`: the handler left the action to the next one.
pub(crate) fn declined(result: &JsValue, context: &mut Context) -> JsResult<bool> {
    let Some(result) = result.as_object() else {
        return Ok(false);
    };
    let handled = JsString::from("handled");
    Ok(result.has_property(handled.clone(), context)?
        && !result.get(handled, context)?.to_boolean())
}
