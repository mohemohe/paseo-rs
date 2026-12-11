use crate::{PluginLogSink, PluginLogStream, PluginSchemaShape, RpcMethodDescriptor};
use boa_engine::module::{Module, SyntheticModule, SyntheticModuleInitializer};
use boa_engine::object::builtins::{JsArray, JsFunction, JsPromise};
use boa_engine::object::{JsObject, ObjectInitializer};
use boa_engine::property::{Attribute, PropertyKey};
use boa_engine::{
    Context, Finalize, JsData, JsError, JsNativeError, JsResult, JsString, JsSymbol, JsValue,
    NativeFunction, Trace, js_string,
};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;

pub(crate) const HOST_PLUGIN: &str = "@getpaseo/plugin";
pub(crate) const HOST_PLUGIN_SERVER: &str = "@getpaseo/plugin/server";
pub(crate) const HOST_PLUGIN_JSX_RUNTIME: &str = "@paseo/plugin-jsx/jsx-runtime";
pub(crate) const HOST_ZOD: &str = "zod";

#[derive(Clone, Trace, Finalize, JsData)]
struct ZodSchemaData {
    kind: ZodSchemaKind,
}

#[derive(Clone, Trace, Finalize)]
enum ZodSchemaKind {
    Number,
    String,
    Object(BTreeMap<String, JsObject>),
}

pub(crate) struct RegisteredRpc {
    pub input: PluginSchemaShape,
    pub output: PluginSchemaShape,
    pub handler: JsFunction,
}

/// Rust-only host state stored in Boa's `HostDefined` context slot. It is only
/// accessed on the owning Boa thread. Host callbacks reach it through `Context`
/// rather than closing over untraced GC values.
pub(crate) struct PluginHostState {
    pub plugin_id: String,
    pub registrations: BTreeMap<String, RegisteredRpc>,
    pub cleanup: Option<JsFunction>,
    pub cleanup_invoked: bool,
    pub log_sink: PluginLogSink,
}

impl PluginHostState {
    pub fn new(plugin_id: String, log_sink: PluginLogSink) -> Self {
        Self {
            plugin_id,
            registrations: BTreeMap::new(),
            cleanup: None,
            cleanup_invoked: false,
            log_sink,
        }
    }

    pub fn method_descriptors(&self) -> Vec<RpcMethodDescriptor> {
        self.registrations
            .iter()
            .map(|(name, registration)| RpcMethodDescriptor {
                name: name.clone(),
                input: registration.input.clone(),
                output: registration.output.clone(),
            })
            .collect()
    }

    fn register_rpc(
        &mut self,
        name: String,
        input: PluginSchemaShape,
        output: PluginSchemaShape,
        handler: JsFunction,
    ) -> Result<(), String> {
        if self.registrations.contains_key(&name) {
            return Err(format!("Duplicate plugin RPC method: {name}"));
        }
        self.registrations.insert(
            name,
            RegisteredRpc {
                input,
                output,
                handler,
            },
        );
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct HostStateHandle(pub Rc<RefCell<PluginHostState>>);

impl HostStateHandle {
    pub fn get(context: &Context) -> Result<Self, JsError> {
        context.get_data::<Self>().cloned().ok_or_else(|| {
            JsNativeError::typ()
                .with_message("plugin host state is unavailable")
                .into()
        })
    }
}

pub(crate) fn host_module(specifier: &str, context: &mut Context) -> JsResult<Module> {
    match specifier {
        HOST_PLUGIN => Ok(create_synthetic_module(
            specifier,
            &["defineRpc"],
            init_plugin_module,
            context,
        )),
        HOST_ZOD => Ok(create_synthetic_module(
            specifier,
            &["z", "object", "number", "string", "default"],
            init_zod_module,
            context,
        )),
        HOST_PLUGIN_SERVER => Ok(create_synthetic_module(
            specifier,
            &[
                "spawnProcess",
                "execCommand",
                "terminateProcess",
                "defineAgentTool",
            ],
            init_server_module,
            context,
        )),
        HOST_PLUGIN_JSX_RUNTIME => Ok(create_synthetic_module(
            specifier,
            &["createElement", "jsx", "jsxs", "Fragment"],
            init_jsx_runtime_module,
            context,
        )),
        _ => Err(JsNativeError::typ()
            .with_message(format!(
                "unsupported module {specifier:?}: host module is not implemented in the plugin server runtime"
            ))
            .into()),
    }
}

fn create_synthetic_module(
    specifier: &str,
    export_names: &[&str],
    initializer: fn(&SyntheticModule, &mut Context) -> JsResult<()>,
    context: &mut Context,
) -> Module {
    let export_names = export_names
        .iter()
        .map(|name| JsString::from(*name))
        .collect::<Vec<_>>();
    Module::synthetic(
        export_names.as_slice(),
        SyntheticModuleInitializer::from_copy_closure(initializer),
        Some(PathBuf::from(specifier)),
        None,
        context,
    )
}

fn init_plugin_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    let define_rpc = NativeFunction::from_copy_closure(define_rpc).to_js_function(context.realm());
    module.set_export(&js_string!("defineRpc"), define_rpc.into())?;
    Ok(())
}

fn init_zod_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    let z = create_z_namespace(context);
    module.set_export(&js_string!("z"), z.clone().into())?;
    module.set_export(&js_string!("default"), z.into())?;

    for (name, function) in [
        ("object", z_object as NativeFunctionCallback),
        ("number", z_number as NativeFunctionCallback),
        ("string", z_string as NativeFunctionCallback),
    ] {
        let function = NativeFunction::from_copy_closure(function).to_js_function(context.realm());
        module.set_export(&JsString::from(name), function.into())?;
    }
    Ok(())
}

type NativeFunctionCallback = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;

fn init_server_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    for name in [
        "spawnProcess",
        "execCommand",
        "terminateProcess",
        "defineAgentTool",
    ] {
        let unsupported = NativeFunction::from_copy_closure(unsupported_server_export)
            .to_js_function(context.realm());
        module.set_export(&JsString::from(name), unsupported.into())?;
    }
    Ok(())
}

fn init_jsx_runtime_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    for (name, function) in [
        (
            "createElement",
            jsx_create_element as NativeFunctionCallback,
        ),
        ("jsx", jsx_automatic as NativeFunctionCallback),
        ("jsxs", jsx_automatic as NativeFunctionCallback),
    ] {
        let function = NativeFunction::from_copy_closure(function).to_js_function(context.realm());
        module.set_export(&JsString::from(name), function.into())?;
    }
    let fragment = JsSymbol::new(Some(js_string!("Paseo JSX Fragment")))
        .ok_or_else(|| type_error("failed to create the JSX fragment symbol"))?;
    module.set_export(&js_string!("Fragment"), fragment.into())?;
    Ok(())
}

enum JsxKeyPrecedence {
    Explicit,
    DefinedProps,
}

fn jsx_automatic(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let type_value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let props = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    create_jsx_element(
        type_value,
        &props,
        args.get(2),
        None,
        JsxKeyPrecedence::DefinedProps,
        context,
    )
}

fn jsx_create_element(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let type_value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let props = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    let children = args.get(2..).unwrap_or(&[]);
    create_jsx_element(
        type_value,
        &props,
        None,
        Some(children),
        JsxKeyPrecedence::Explicit,
        context,
    )
}

fn create_jsx_element(
    type_value: JsValue,
    props_value: &JsValue,
    explicit_key: Option<&JsValue>,
    children: Option<&[JsValue]>,
    key_precedence: JsxKeyPrecedence,
    context: &mut Context,
) -> JsResult<JsValue> {
    let (props, props_key) = copy_jsx_props(props_value, context)?;
    let key = match key_precedence {
        JsxKeyPrecedence::DefinedProps => match props_key {
            Some(key) if !key.is_undefined() => Some(key),
            _ => explicit_key.cloned(),
        },
        JsxKeyPrecedence::Explicit => match explicit_key {
            Some(key) if !key.is_undefined() => Some(key.clone()),
            _ => props_key,
        },
    };
    let key = match key {
        Some(key) if !key.is_undefined() => JsValue::from(key.to_string(context)?),
        _ => JsValue::null(),
    };

    if let Some(children) = children {
        if children.len() == 1 {
            props.create_data_property_or_throw(
                js_string!("children"),
                children[0].clone(),
                context,
            )?;
        } else if children.len() > 1 {
            props.create_data_property_or_throw(
                js_string!("children"),
                JsArray::from_iter(children.iter().cloned(), context),
                context,
            )?;
        }
    }

    let mut element = ObjectInitializer::new(context);
    element.property(js_string!("type"), type_value, Attribute::all());
    element.property(js_string!("key"), key, Attribute::all());
    element.property(js_string!("props"), props, Attribute::all());
    Ok(element.build().into())
}

fn copy_jsx_props(
    source: &JsValue,
    context: &mut Context,
) -> JsResult<(JsObject, Option<JsValue>)> {
    let props = JsObject::with_object_proto(context.intrinsics());
    let mut key = None;
    let Some(source_object) = source.as_object() else {
        return Ok((props, key));
    };
    for property_key in source_object.own_property_keys(context)? {
        let name = match &property_key {
            PropertyKey::String(string) => string.to_std_string_escaped(),
            PropertyKey::Index(index) => index.get().to_string(),
            PropertyKey::Symbol(_) => continue,
        };
        let value = source_object.get(property_key.clone(), context)?;
        if name == "key" {
            key = Some(value);
        } else {
            props.create_data_property_or_throw(property_key, value, context)?;
        }
    }
    Ok((props, key))
}

fn create_z_namespace(context: &mut Context) -> JsObject {
    let mut z = ObjectInitializer::new(context);
    z.function(
        NativeFunction::from_copy_closure(z_object),
        js_string!("object"),
        1,
    );
    z.function(
        NativeFunction::from_copy_closure(z_number),
        js_string!("number"),
        0,
    );
    z.function(
        NativeFunction::from_copy_closure(z_string),
        js_string!("string"),
        0,
    );
    z.build()
}

fn create_zod_schema(kind: ZodSchemaKind, context: &mut Context) -> JsObject {
    let mut schema = ObjectInitializer::with_native_data(ZodSchemaData { kind }, context);
    schema.function(
        NativeFunction::from_copy_closure(zod_parse),
        js_string!("parse"),
        1,
    );
    schema.function(
        NativeFunction::from_copy_closure(zod_safe_parse),
        js_string!("safeParse"),
        1,
    );
    schema.function(
        NativeFunction::from_copy_closure(zod_parse_async),
        js_string!("parseAsync"),
        1,
    );
    schema.build()
}

fn z_object(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let Some(shape_object) = shape.as_object() else {
        return Err(type_error("z.object expects an object shape"));
    };
    let mut fields = BTreeMap::new();
    for (key, name) in own_string_keys(&shape_object, context)? {
        let value = shape_object.get(key, context)?;
        let Some(schema_object) = value.as_object() else {
            return Err(type_error(format!(
                "z.object field {name:?} is not a supported schema object"
            )));
        };
        if schema_object.downcast_ref::<ZodSchemaData>().is_none() {
            return Err(type_error(format!(
                "z.object field {name:?} is not a schema created by this zod subset"
            )));
        }
        fields.insert(name, schema_object);
    }
    Ok(create_zod_schema(ZodSchemaKind::Object(fields), context).into())
}

fn z_number(_this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(ZodSchemaKind::Number, context).into())
}

fn z_string(_this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(ZodSchemaKind::String, context).into())
}

fn zod_parse(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    parse_zod_input(this, args, context).map(|(normalized, _)| normalized)
}

fn zod_safe_parse(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let result = parse_zod_input(this, args, context);
    let mut object = ObjectInitializer::new(context);
    match result {
        Ok((normalized, _)) => {
            object.property(js_string!("success"), true, Attribute::all());
            object.property(js_string!("data"), normalized, Attribute::all());
        }
        Err(error) => {
            object.property(js_string!("success"), false, Attribute::all());
            object.property(
                js_string!("error"),
                js_string!(error.to_string().as_str()),
                Attribute::all(),
            );
        }
    }
    Ok(object.build().into())
}

fn zod_parse_async(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let result = parse_zod_input(this, args, context).map(|(normalized, _)| normalized);
    Ok(JsPromise::from_result(result, context)?.into())
}

fn parse_zod_input(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<(JsValue, PluginSchemaShape)> {
    let shape = schema_shape_from_value(this).map_err(type_error)?;
    let input = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let json = input
        .to_json(context)
        .map_err(|error| type_error(format!("zod input is not JSON-compatible: {error}")))?
        .ok_or_else(|| type_error("zod input must not be undefined"))?;
    let normalized = shape.validate(&json).map_err(type_error)?;
    let normalized = JsValue::from_json(&normalized, context)
        .map_err(|error| type_error(format!("could not convert zod output: {error}")))?;
    Ok((normalized, shape))
}

pub(crate) fn schema_shape_from_value(value: &JsValue) -> Result<PluginSchemaShape, String> {
    let Some(object) = value.as_object() else {
        return Err("schema value is not an object".to_owned());
    };
    schema_shape_from_object(&object)
}

fn schema_shape_from_object(object: &JsObject) -> Result<PluginSchemaShape, String> {
    let Some(data) = object.downcast_ref::<ZodSchemaData>() else {
        return Err("schema object was not created by the supported zod subset".to_owned());
    };
    match &data.kind {
        ZodSchemaKind::Number => Ok(PluginSchemaShape::Number),
        ZodSchemaKind::String => Ok(PluginSchemaShape::String),
        ZodSchemaKind::Object(fields) => {
            let mut shape = BTreeMap::new();
            for (name, object) in fields {
                shape.insert(name.clone(), schema_shape_from_object(object)?);
            }
            Ok(PluginSchemaShape::Object { fields: shape })
        }
    }
}

fn define_rpc(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let definition = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let Some(definition_object) = definition.as_object() else {
        return Err(type_error("defineRpc expects a definition object"));
    };
    let name_value = definition_object.get(js_string!("name"), context)?;
    let Some(name) = name_value.as_string() else {
        return Err(type_error("plugin RPC definition requires a string name"));
    };
    let original_name = name.to_std_string_escaped();
    let normalized_name = original_name.trim().to_owned();
    if !valid_rpc_name(&normalized_name) {
        return Err(type_error(format!(
            "Invalid plugin RPC method: {original_name}"
        )));
    }

    let result = JsObject::with_object_proto(context.intrinsics());
    for (key, property_name) in own_string_keys(&definition_object, context)? {
        let value = if property_name == "name" {
            js_string!(normalized_name.as_str()).into()
        } else {
            definition_object.get(key.clone(), context)?
        };
        result.create_data_property_or_throw(key, value, context)?;
    }
    if !result.has_own_property(js_string!("name"), context)? {
        return Err(type_error("plugin RPC definition requires a name"));
    }
    Ok(result.into())
}

fn server_handle(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let contract = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let handler = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    let Some(contract_object) = contract.as_object() else {
        return Err(type_error("server.handle expects an RPC contract object"));
    };
    let event = contract_object.get(js_string!("event"), context)?;
    if !event.is_undefined() {
        return Err(type_error(
            "plugin subscriptions are unsupported in the Boa server runtime",
        ));
    }

    let name_value = contract_object.get(js_string!("name"), context)?;
    let Some(name) = name_value.as_string() else {
        return Err(type_error("plugin RPC contract requires a string name"));
    };
    let normalized_name = name.to_std_string_escaped().trim().to_owned();
    if !valid_rpc_name(&normalized_name) {
        return Err(type_error(format!(
            "Invalid plugin RPC method: {}",
            name.to_std_string_escaped()
        )));
    }

    let input_value = contract_object.get(js_string!("input"), context)?;
    let output_value = contract_object.get(js_string!("output"), context)?;
    let input = schema_shape_from_value(&input_value).map_err(|message| {
        type_error(format!(
            "invalid input schema for plugin RPC {normalized_name}: {message}"
        ))
    })?;
    let output = schema_shape_from_value(&output_value).map_err(|message| {
        type_error(format!(
            "invalid output schema for plugin RPC {normalized_name}: {message}"
        ))
    })?;

    let Some(handler_object) = handler.as_object() else {
        return Err(type_error(format!(
            "Plugin RPC {normalized_name} must provide a handler"
        )));
    };
    let Some(handler) = JsFunction::from_object(handler_object) else {
        return Err(type_error(format!(
            "Plugin RPC {normalized_name} must provide a handler"
        )));
    };

    let state = HostStateHandle::get(context)?;
    state
        .0
        .borrow_mut()
        .register_rpc(normalized_name, input, output, handler)
        .map_err(type_error)?;
    Ok(JsValue::undefined())
}

pub(crate) fn create_server_context(context: &mut Context) -> JsObject {
    let mut server = ObjectInitializer::new(context);
    server.function(
        NativeFunction::from_copy_closure(server_handle),
        js_string!("handle"),
        2,
    );
    for name in [
        "registerSettings",
        "registerProvider",
        "registerUsageSource",
        "registerWorktreeManager",
        "registerTunnelProvider",
        "addHook",
        "on",
        "before",
    ] {
        server.function(
            NativeFunction::from_copy_closure(unsupported_server_method),
            JsString::from(name),
            0,
        );
    }
    let notifications = ObjectInitializer::new(server.context()).build();
    server.property(js_string!("notifications"), notifications, Attribute::all());
    server.build()
}

pub(crate) fn create_handler_context(context: &mut Context) -> JsObject {
    let mut handler = ObjectInitializer::new(context);
    handler.property(js_string!("paseo"), JsValue::null(), Attribute::all());
    handler.build()
}

pub(crate) fn install_console(context: &mut Context) -> JsResult<()> {
    let console = {
        let mut console = ObjectInitializer::new(context);
        console.function(
            NativeFunction::from_copy_closure(console_log),
            js_string!("log"),
            0,
        );
        console.function(
            NativeFunction::from_copy_closure(console_info),
            js_string!("info"),
            0,
        );
        console.function(
            NativeFunction::from_copy_closure(console_debug),
            js_string!("debug"),
            0,
        );
        console.function(
            NativeFunction::from_copy_closure(console_warn),
            js_string!("warn"),
            0,
        );
        console.function(
            NativeFunction::from_copy_closure(console_error),
            js_string!("error"),
            0,
        );
        console.build()
    };
    context.register_global_property(js_string!("console"), console, Attribute::all())
}

fn console_log(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    emit_console(args, PluginLogStream::Stdout, context)
}

fn console_info(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    emit_console(args, PluginLogStream::Stdout, context)
}

fn console_debug(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    emit_console(args, PluginLogStream::Stdout, context)
}

fn console_warn(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    emit_console(args, PluginLogStream::Stderr, context)
}

fn console_error(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    emit_console(args, PluginLogStream::Stderr, context)
}

fn emit_console(
    args: &[JsValue],
    stream: PluginLogStream,
    context: &mut Context,
) -> JsResult<JsValue> {
    let mut parts = Vec::with_capacity(args.len());
    for value in args {
        parts.push(value.to_string(context)?.to_std_string_escaped());
    }
    let state = HostStateHandle::get(context)?;
    let sink = state.0.borrow().log_sink.clone();
    sink.emit(stream, parts.join(" "));
    Ok(JsValue::undefined())
}

fn unsupported_server_method(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Err(type_error(
        "this PluginServerContext capability is unsupported in the Boa server runtime",
    ))
}

fn unsupported_server_export(
    _this: &JsValue,
    _args: &[JsValue],
    _context: &mut Context,
) -> JsResult<JsValue> {
    Err(type_error(
        "unsupported module \"@getpaseo/plugin/server\": export capability is unsupported in the Boa server runtime",
    ))
}

pub(crate) fn valid_rpc_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z'))
        && bytes.all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
}

fn own_string_keys(
    object: &JsObject,
    context: &mut Context,
) -> JsResult<Vec<(PropertyKey, String)>> {
    let mut keys = Vec::new();
    for key in object.own_property_keys(context)? {
        let name = match &key {
            PropertyKey::String(string) => string.to_std_string_escaped(),
            PropertyKey::Index(index) => index.get().to_string(),
            PropertyKey::Symbol(_) => {
                return Err(type_error(
                    "symbol properties are unsupported in plugin host contracts",
                ));
            }
        };
        keys.push((key, name));
    }
    Ok(keys)
}

fn type_error(message: impl Into<String>) -> JsError {
    JsNativeError::typ().with_message(message.into()).into()
}
