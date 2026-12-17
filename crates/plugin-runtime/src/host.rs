use crate::{PluginLogSink, PluginLogStream, PluginSchemaShape, RpcMethodDescriptor};
use boa_engine::module::{Module, SyntheticModule, SyntheticModuleInitializer};
use boa_engine::object::builtins::{JsArray, JsFunction, JsPromise, JsUint8Array};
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
    // Owned serializable data, with no references into Boa's heap.
    #[unsafe_ignore_trace]
    shape: PluginSchemaShape,
}

pub(crate) struct RegisteredRpc {
    pub input: PluginSchemaShape,
    pub output: PluginSchemaShape,
    pub subscription: bool,
    pub handler: JsFunction,
}

/// Rust-only host state stored in Boa's `HostDefined` context slot. It is only
/// accessed on the owning Boa thread. Host callbacks reach it through `Context`
/// rather than closing over untraced GC values.
pub(crate) struct PaseoSubscriptionCallbacks {
    pub emit: JsFunction,
    pub closed: JsFunction,
}

pub(crate) struct PluginHostState {
    pub plugin_id: String,
    pub registrations: BTreeMap<String, RegisteredRpc>,
    pub cleanup: Option<JsFunction>,
    pub cleanup_invoked: bool,
    pub daemon_sink: Option<std::sync::Arc<crate::PluginHostEventSink>>,
    pub daemon_pending: BTreeMap<u64, boa_engine::builtins::promise::ResolvingFunctions>,
    pub startup_notifications: Vec<crate::PluginHostEvent>,
    next_daemon_request: u64,
    pub lifecycle: std::sync::Arc<std::sync::Mutex<crate::LifecycleCapabilities>>,
    pub lifecycle_sink: Option<std::sync::Arc<crate::PluginHostEventSink>>,
    pub timeline_sink: Option<std::sync::Arc<crate::PluginHostEventSink>>,
    pub timeline_pending: BTreeMap<u64, boa_engine::builtins::promise::ResolvingFunctions>,
    next_append: u64,
    pub paseo_pending: BTreeMap<u64, boa_engine::builtins::promise::ResolvingFunctions>,
    pub paseo_subscriptions: BTreeMap<u64, PaseoSubscriptionCallbacks>,
    next_paseo_subscription: u64,
    /// The plugin's single `PaseoApi` instance, shared by every RPC and
    /// subscription handler invocation on this Boa context.
    pub paseo_api: Option<JsObject>,
    pub log_sink: PluginLogSink,
}

impl PluginHostState {
    pub fn new(plugin_id: String, log_sink: PluginLogSink) -> Self {
        Self {
            plugin_id,
            registrations: BTreeMap::new(),
            cleanup: None,
            daemon_sink: None,
            daemon_pending: BTreeMap::new(),
            startup_notifications: Vec::new(),
            next_daemon_request: 0,
            lifecycle: Default::default(),
            lifecycle_sink: None,
            timeline_sink: None,
            timeline_pending: BTreeMap::new(),
            next_append: 0,
            paseo_pending: BTreeMap::new(),
            paseo_subscriptions: BTreeMap::new(),
            next_paseo_subscription: 0,
            paseo_api: None,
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
                subscription: registration.subscription,
            })
            .collect()
    }

    fn register_rpc(
        &mut self,
        name: String,
        input: PluginSchemaShape,
        output: PluginSchemaShape,
        subscription: bool,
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
                subscription,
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
            &["defineRpc", "defineSubscription"],
            init_plugin_module,
            context,
        )),
        HOST_ZOD => {
            let mut names = vec!["z", "default"];
            names.extend(ZOD_EXPORTS.iter().map(|(name, _)| *name));
            Ok(create_synthetic_module(specifier, &names, init_zod_module, context))
        }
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
    module.set_export(&js_string!("defineRpc"), define_rpc.clone().into())?;
    module.set_export(&js_string!("defineSubscription"), define_rpc.into())?;
    Ok(())
}

const ZOD_EXPORTS: &[(&str, NativeFunctionCallback)] = &[
    ("object", z_object),
    ("array", z_array),
    ("enum", z_enum),
    ("literal", z_literal),
    ("number", z_number),
    ("string", z_string),
    ("boolean", z_boolean),
    ("null", z_null),
    ("void", z_void),
    ("unknown", z_unknown),
    ("any", z_unknown),
    ("instanceof", z_instanceof),
    ("union", z_union),
];

fn init_zod_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    let z = JsObject::with_object_proto(context.intrinsics());
    let factory = context.eval(boa_engine::Source::from_bytes(include_str!(
        "refinements.js"
    )))?;
    let wrap = factory.as_callable().expect("zod refinement factory");
    for &(name, function) in ZOD_EXPORTS {
        let function = NativeFunction::from_copy_closure(function).to_js_function(context.realm());
        let function = wrap.call(
            &JsValue::undefined(),
            &[JsString::from(name).into(), function.into()],
            context,
        )?;
        z.create_data_property_or_throw(JsString::from(name), function.clone(), context)?;
        module.set_export(&JsString::from(name), function)?;
    }
    module.set_export(&js_string!("z"), z.clone().into())?;
    module.set_export(&js_string!("default"), z.into())?;
    Ok(())
}

type NativeFunctionCallback = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;

fn init_server_module(module: &SyntheticModule, context: &mut Context) -> JsResult<()> {
    let define =
        NativeFunction::from_copy_closure(define_agent_tool).to_js_function(context.realm());
    module.set_export(&js_string!("defineAgentTool"), define.into())?;
    for name in ["spawnProcess", "execCommand", "terminateProcess"] {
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

fn define_agent_tool(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let tool = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("defineAgentTool expects a definition object"))?;
    let value = tool.get(js_string!("name"), context)?;
    let name = value.to_string(context)?.to_std_string_escaped();
    if !value.is_string()
        || name.len() > 64
        || !name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(JsNativeError::error()
            .with_message(format!("Invalid agent tool name: {name}"))
            .into());
    }
    Ok(tool.into())
}

// Refinements preserve the underlying string/number builder methods.
fn schema_base(mut base: &mut PluginSchemaShape) -> &mut PluginSchemaShape {
    while let PluginSchemaShape::Described { inner, .. }
    | PluginSchemaShape::Bounded { inner, .. } = base
    {
        base = inner;
    }
    base
}

fn create_zod_schema(mut shape: PluginSchemaShape, context: &mut Context) -> JsObject {
    let base = schema_base(&mut shape);
    let number = matches!(base, PluginSchemaShape::Number | PluginSchemaShape::Integer);
    let string = matches!(base, PluginSchemaShape::String);
    let mut schema = ObjectInitializer::with_native_data(ZodSchemaData { shape }, context);
    schema.function(
        NativeFunction::from_copy_closure(z_json_schema),
        js_string!("toJSONSchema"),
        0,
    );
    schema.function(
        NativeFunction::from_copy_closure(z_describe),
        js_string!("describe"),
        1,
    );
    // The JS wrapper attaches checks to a fresh schema with the same native shape.
    schema.function(
        NativeFunction::from_copy_closure(|this, _, ctx| {
            let shape = schema_shape_from_value(this).map_err(type_error)?;
            Ok(create_zod_schema(shape, ctx).into())
        }),
        js_string!("refine"),
        2,
    );
    if number || string {
        schema.function(
            NativeFunction::from_copy_closure(|this, args, ctx| z_bound(this, args, ctx, true)),
            js_string!("min"),
            1,
        );
        schema.function(
            NativeFunction::from_copy_closure(|this, args, ctx| z_bound(this, args, ctx, false)),
            js_string!("max"),
            1,
        );
    }
    if number {
        schema.function(
            NativeFunction::from_copy_closure(z_int),
            js_string!("int"),
            0,
        );
    }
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
    schema.function(
        NativeFunction::from_copy_closure(z_optional),
        js_string!("optional"),
        0,
    );
    schema.function(
        NativeFunction::from_copy_closure(z_nullable),
        js_string!("nullable"),
        0,
    );
    schema.function(
        NativeFunction::from_copy_closure(z_nullish),
        js_string!("nullish"),
        0,
    );
    schema.build()
}

fn z_json_schema(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = schema_shape_from_value(this).map_err(type_error)?;
    JsValue::from_json(&shape.input_schema(), context)
}

fn z_describe(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let description = args
        .first()
        .and_then(JsValue::as_string)
        .ok_or_else(|| type_error("describe expects a string"))?
        .to_std_string_escaped();
    let inner = Box::new(schema_shape_from_value(this).map_err(type_error)?);
    Ok(create_zod_schema(PluginSchemaShape::Described { inner, description }, context).into())
}

fn z_bound(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    minimum: bool,
) -> JsResult<JsValue> {
    let bound = args
        .first()
        .and_then(JsValue::as_number)
        .filter(|n| n.is_finite())
        .ok_or_else(|| type_error("expected a finite bound"))?;
    let mut inner = Box::new(schema_shape_from_value(this).map_err(type_error)?);
    let base = schema_base(&mut inner);
    if matches!(base, PluginSchemaShape::String) && (bound < 0.0 || bound.fract() != 0.0) {
        return Err(type_error("expected a nonnegative integer length"));
    }
    let n = if bound.fract() == 0.0 && bound.abs() <= 9_007_199_254_740_991.0 {
        serde_json::Number::from(bound as i64)
    } else {
        serde_json::Number::from_f64(bound).ok_or_else(|| type_error("invalid bound"))?
    };
    let (min, max) = if minimum {
        (Some(n), None)
    } else {
        (None, Some(n))
    };
    Ok(create_zod_schema(PluginSchemaShape::Bounded { inner, min, max }, context).into())
}

fn z_optional(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let inner = Box::new(schema_shape_from_value(this).map_err(type_error)?);
    Ok(create_zod_schema(PluginSchemaShape::Optional { inner }, context).into())
}

fn z_nullable(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let inner = Box::new(schema_shape_from_value(this).map_err(type_error)?);
    Ok(create_zod_schema(PluginSchemaShape::Nullable { inner }, context).into())
}

fn z_array(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let item = args
        .first()
        .ok_or_else(|| type_error("z.array expects an item schema"))?;
    let items = Box::new(schema_shape_from_value(item).map_err(type_error)?);
    Ok(create_zod_schema(PluginSchemaShape::Array { items }, context).into())
}

fn z_enum(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let value = args
        .first()
        .ok_or_else(|| type_error("z.enum expects an array of strings"))?;
    let values = value
        .to_json(context)?
        .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
        .ok_or_else(|| type_error("z.enum expects an array of strings"))?;
    Ok(create_zod_schema(PluginSchemaShape::Enum { values }, context).into())
}

fn z_literal(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let value = args
        .first()
        .filter(|v| !v.is_object())
        .ok_or_else(|| type_error("z.literal expects a JSON scalar"))?
        .to_json(context)?
        .ok_or_else(|| type_error("z.literal expects a JSON scalar"))?;
    Ok(create_zod_schema(PluginSchemaShape::Literal { value }, context).into())
}

fn z_nullish(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    z_optional(&z_nullable(this, args, context)?, args, context)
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
        let field = schema_object
            .downcast_ref::<ZodSchemaData>()
            .ok_or_else(|| {
                type_error(format!(
                    "z.object field {name:?} is not a schema created by this zod subset"
                ))
            })?;
        fields.insert(name, field.shape.clone());
    }
    Ok(create_zod_schema(PluginSchemaShape::Object { fields }, context).into())
}

fn z_number(_this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(PluginSchemaShape::Number, context).into())
}

fn z_int(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let mut shape = schema_shape_from_value(this).map_err(type_error)?;
    *schema_base(&mut shape) = PluginSchemaShape::Integer;
    Ok(create_zod_schema(shape, context).into())
}

fn z_string(_this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(PluginSchemaShape::String, context).into())
}

fn z_boolean(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(PluginSchemaShape::Boolean, context).into())
}

fn z_null(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(PluginSchemaShape::Null, context).into())
}

fn z_void(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(PluginSchemaShape::Void, context).into())
}

fn z_unknown(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(PluginSchemaShape::Unknown, context).into())
}

fn z_instanceof(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let uint8 = context
        .intrinsics()
        .constructors()
        .typed_uint8_array()
        .constructor();
    if args.first().and_then(JsValue::as_object).as_ref() != Some(&uint8) {
        return Err(type_error("only z.instanceof(Uint8Array) is supported"));
    }
    Ok(create_zod_schema(PluginSchemaShape::Uint8Array, context).into())
}

fn z_union(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let array = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("z.union expects an array of schemas"))?;
    let array = JsArray::from_object(array)?;
    let mut options = Vec::new();
    for index in 0..array.length(context)? {
        let option = array.get(index, context)?;
        options.push(
            schema_shape_from_value(&option)
                .map_err(|_| type_error("z.union expects an array of schemas"))?,
        );
    }
    Ok(create_zod_schema(PluginSchemaShape::Union { options }, context).into())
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
    if let Some(object) = input.as_object()
        && JsUint8Array::from_object(object).is_ok()
    {
        return if shape.accepts_bytes() {
            Ok((input, shape))
        } else {
            Err(type_error("schema does not accept Uint8Array"))
        };
    }
    let json = input
        .to_json(context)
        .map_err(|error| type_error(format!("zod input is not JSON-compatible: {error}")))?;
    let Some(normalized) = shape.validate_input(json.as_ref()).map_err(type_error)? else {
        return Ok((JsValue::undefined(), shape));
    };
    let normalized = JsValue::from_json(&normalized, context)
        .map_err(|error| type_error(format!("could not convert zod output: {error}")))?;
    Ok((normalized, shape))
}

pub(crate) fn schema_shape_from_value(value: &JsValue) -> Result<PluginSchemaShape, String> {
    let Some(object) = value.as_object() else {
        return Err("schema value is not an object".to_owned());
    };
    object
        .downcast_ref::<ZodSchemaData>()
        .map(|data| data.shape.clone())
        .ok_or_else(|| "schema object was not created by the supported zod subset".to_owned())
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
    let subscription = !event.is_undefined();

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
    let (schema_name, output_value) = if subscription {
        ("event", event)
    } else {
        (
            "output",
            contract_object.get(js_string!("output"), context)?,
        )
    };
    let input = schema_shape_from_value(&input_value).map_err(|message| {
        type_error(format!(
            "invalid input schema for plugin RPC {normalized_name}: {message}"
        ))
    })?;
    let output = schema_shape_from_value(&output_value).map_err(|message| {
        type_error(format!(
            "invalid {schema_name} schema for plugin RPC {normalized_name}: {message}"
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
        .register_rpc(normalized_name, input, output, subscription, handler)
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
    server.function(
        NativeFunction::from_copy_closure(server_handle),
        js_string!("subscribe"),
        2,
    );
    for name in [
        "registerSettings",
        "registerProvider",
        "registerUsageSource",
        "registerTunnelProvider",
        "on",
        "before",
    ] {
        server.function(
            NativeFunction::from_copy_closure(unsupported_server_method),
            JsString::from(name),
            0,
        );
    }
    let notifications = ObjectInitializer::new(server.context())
        .function(
            NativeFunction::from_copy_closure(notification_send),
            js_string!("send"),
            1,
        )
        .build();
    server.property(js_string!("notifications"), notifications, Attribute::all());
    server.build()
}

fn create_paseo_api(context: &mut Context) -> JsObject {
    let agents_ref = NativeFunction::from_copy_closure(agent_ref).to_js_function(context.realm());
    let request = NativeFunction::from_copy_closure(paseo_request).to_js_function(context.realm());
    let subscribe =
        NativeFunction::from_copy_closure(paseo_subscribe).to_js_function(context.realm());
    let release = NativeFunction::from_copy_closure(paseo_release).to_js_function(context.realm());
    let factory = context
        .eval(boa_engine::Source::from_bytes(include_str!(
            "runtime/paseo.js"
        )))
        .expect("paseo API factory evaluates");
    let paseo = factory
        .as_callable()
        .expect("paseo API factory is callable")
        .call(
            &JsValue::undefined(),
            &[
                agents_ref.into(),
                request.into(),
                subscribe.into(),
                release.into(),
            ],
            context,
        )
        .expect("paseo API factory succeeds");
    paseo
        .as_object()
        .expect("paseo API factory returns an object")
}

pub(crate) fn create_handler_context(context: &mut Context) -> JsObject {
    let state = HostStateHandle::get(context).expect("plugin host state is installed");
    let cached = state.0.borrow().paseo_api.clone();
    let paseo = match cached {
        Some(paseo) => paseo,
        None => {
            let paseo = create_paseo_api(context);
            state.0.borrow_mut().paseo_api = Some(paseo.clone());
            paseo
        }
    };
    ObjectInitializer::new(context)
        .property(js_string!("paseo"), paseo, Attribute::all())
        .build()
}

fn paseo_subscribe(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let method = args
        .first()
        .and_then(JsValue::as_string)
        .ok_or_else(|| type_error("Expected a Paseo API method name"))?
        .to_std_string_escaped();
    let payload = match args.get(1).cloned().unwrap_or_default() {
        value if value.is_undefined() || value.is_null() => serde_json::json!({}),
        value => {
            crate::runtime::json_object_argument(value, "Paseo API options", "paseo API", context)?
        }
    };
    let emit = args
        .get(2)
        .and_then(JsValue::as_object)
        .and_then(JsFunction::from_object)
        .ok_or_else(|| type_error("Expected a subscription event handler"))?;
    let closed = args
        .get(3)
        .and_then(JsValue::as_object)
        .and_then(JsFunction::from_object)
        .ok_or_else(|| type_error("Expected a subscription close handler"))?;
    let state = HostStateHandle::get(context)?;
    let (promise, resolvers) = JsPromise::new_pending(context);
    let (sink, subscription_id) = {
        let mut state = state.0.borrow_mut();
        if state.cleanup_invoked {
            return Err(JsNativeError::error()
                .with_message("Plugin is stopping")
                .into());
        }
        let sink = state
            .timeline_sink
            .clone()
            .or_else(|| state.daemon_sink.clone());
        if sink.is_none() && state.cleanup.is_some() {
            return Err(type_error("No daemon connected"));
        }
        state.next_paseo_subscription += 1;
        let subscription_id = state.next_paseo_subscription;
        state.paseo_pending.insert(subscription_id, resolvers);
        state
            .paseo_subscriptions
            .insert(subscription_id, PaseoSubscriptionCallbacks { emit, closed });
        (sink, subscription_id)
    };
    let event = crate::PluginHostEvent::PaseoSubscribe {
        request_id: subscription_id,
        method,
        payload,
    };
    if let Some(sink) = sink {
        sink(&event);
    } else {
        state.0.borrow_mut().startup_notifications.push(event);
    }
    let result = ObjectInitializer::new(context)
        .property(
            js_string!("id"),
            JsValue::from(subscription_id as f64),
            Attribute::all(),
        )
        .property(js_string!("promise"), promise, Attribute::all())
        .build();
    Ok(result.into())
}

fn paseo_release(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(subscription_id) = args
        .first()
        .and_then(JsValue::as_number)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| value as u64)
    else {
        return Err(type_error("Expected a subscription id"));
    };
    let state = HostStateHandle::get(context)?;
    let sink = {
        let mut state = state.0.borrow_mut();
        state.paseo_subscriptions.remove(&subscription_id);
        if let Some(resolvers) = state.paseo_pending.remove(&subscription_id) {
            let error = JsNativeError::error().with_message("Subscription released");
            let value = error.into_opaque(context);
            let _ = resolvers
                .reject
                .call(&JsValue::undefined(), &[JsValue::from(value)], context);
        }
        state
            .timeline_sink
            .clone()
            .or_else(|| state.daemon_sink.clone())
    };
    if let Some(sink) = sink {
        sink(&crate::PluginHostEvent::PaseoRelease { subscription_id });
    }
    Ok(JsValue::undefined())
}

fn paseo_request(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let result = (|| -> JsResult<JsValue> {
        let Some(method) = args.first().and_then(JsValue::as_string) else {
            return Err(type_error("Expected a Paseo API method name"));
        };
        let method = method.to_std_string_escaped();
        let payload = match args.get(1).cloned().unwrap_or_default() {
            value if value.is_undefined() || value.is_null() => serde_json::json!({}),
            value => crate::runtime::json_object_argument(
                value,
                "Paseo API options",
                "paseo API",
                context,
            )?,
        };
        timeline_request(context, |request_id| crate::PluginHostEvent::PaseoCall {
            request_id,
            method,
            payload,
        })
    })();
    promise_or_rejection(result, context)
}

fn agent_ref(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let agent = args
        .first()
        .ok_or_else(|| type_error("agents.ref requires an agent"))?;
    let id = if let Some(object) = agent.as_object() {
        object.get(js_string!("id"), context)?
    } else {
        agent.clone()
    };
    let id = id
        .as_string()
        .ok_or_else(|| type_error("Expected an agent id"))?;
    let timeline = ObjectInitializer::new(context)
        .function(
            NativeFunction::from_copy_closure_with_captures(timeline_append, id.clone()),
            js_string!("append"),
            1,
        )
        .function(
            NativeFunction::from_copy_closure_with_captures(timeline_refetch, id.clone()),
            js_string!("refetch"),
            1,
        )
        .build();
    Ok(ObjectInitializer::new(context)
        .property(js_string!("id"), id.clone(), Attribute::all())
        .property(js_string!("timeline"), timeline, Attribute::all())
        .function(
            NativeFunction::from_copy_closure_with_captures(agent_send, id.clone()),
            js_string!("send"),
            2,
        )
        .function(
            NativeFunction::from_copy_closure_with_captures(agent_respond_to_permission, id),
            js_string!("respondToPermission"),
            1,
        )
        .build()
        .into())
}

fn timeline_append(
    _this: &JsValue,
    args: &[JsValue],
    agent_id: &JsString,
    context: &mut Context,
) -> JsResult<JsValue> {
    let item = crate::runtime::timeline_item(args.first().cloned().unwrap_or_default(), context)?;
    let state = HostStateHandle::get(context)?;
    let (promise, resolvers) = JsPromise::new_pending(context);
    let (sink, request_id) = {
        let mut state = state.0.borrow_mut();
        let sink = state
            .timeline_sink
            .clone()
            .or_else(|| state.daemon_sink.clone())
            .ok_or_else(|| type_error("No daemon connected"))?;
        state.next_append += 1;
        let request_id = state.next_append;
        state.timeline_pending.insert(request_id, resolvers);
        (sink, request_id)
    };
    sink(&crate::PluginHostEvent::TimelineAppend {
        request_id,
        agent_id: agent_id.to_std_string_escaped(),
        item,
    });
    Ok(promise.into())
}

fn timeline_request(
    context: &mut Context,
    build: impl FnOnce(u64) -> crate::PluginHostEvent,
) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let (promise, resolvers) = JsPromise::new_pending(context);
    let (sink, request_id) = {
        let mut state = state.0.borrow_mut();
        let sink = state
            .timeline_sink
            .clone()
            .or_else(|| state.daemon_sink.clone())
            .ok_or_else(|| type_error("No daemon connected"))?;
        state.next_append += 1;
        let request_id = state.next_append;
        state.timeline_pending.insert(request_id, resolvers);
        (sink, request_id)
    };
    sink(&build(request_id));
    Ok(promise.into())
}

fn promise_or_rejection(result: JsResult<JsValue>, context: &mut Context) -> JsResult<JsValue> {
    match result {
        Err(error) if error.as_engine().is_none() => Ok(JsPromise::reject(error, context)?.into()),
        other => other,
    }
}

fn timeline_refetch(
    _this: &JsValue,
    args: &[JsValue],
    agent_id: &JsString,
    context: &mut Context,
) -> JsResult<JsValue> {
    let result = crate::runtime::timeline_refetch_options(
        args.first().cloned().unwrap_or_default(),
        context,
    )
    .and_then(|options| {
        timeline_request(context, |request_id| {
            crate::PluginHostEvent::TimelineRefetch {
                request_id,
                agent_id: agent_id.to_std_string_escaped(),
                options,
            }
        })
    });
    promise_or_rejection(result, context)
}

fn agent_send(
    _this: &JsValue,
    args: &[JsValue],
    agent_id: &JsString,
    context: &mut Context,
) -> JsResult<JsValue> {
    let result = (|| -> JsResult<JsValue> {
        let Some(text) = args.first().and_then(JsValue::as_string) else {
            return Err(type_error("Expected a message text"));
        };
        let text = text.to_std_string_escaped();
        let options = crate::runtime::send_message_options(
            args.get(1).cloned().unwrap_or_default(),
            context,
        )?;
        timeline_request(context, |request_id| crate::PluginHostEvent::AgentSend {
            request_id,
            agent_id: agent_id.to_std_string_escaped(),
            text,
            options,
        })
    })();
    promise_or_rejection(result, context)
}

fn agent_respond_to_permission(
    _this: &JsValue,
    args: &[JsValue],
    agent_id: &JsString,
    context: &mut Context,
) -> JsResult<JsValue> {
    let result = crate::runtime::respond_to_permission_input(
        args.first().cloned().unwrap_or_default(),
        context,
    )
    .and_then(|(permission_request_id, response)| {
        timeline_request(context, |request_id| {
            crate::PluginHostEvent::RespondToPermission {
                request_id,
                agent_id: agent_id.to_std_string_escaped(),
                permission_request_id,
                response,
            }
        })
    });
    promise_or_rejection(result, context)
}

fn notification_send(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let result =
        crate::runtime::notification_input(args.first().cloned().unwrap_or_default(), context)
            .and_then(|input| {
                daemon_request(context, |request_id| {
                    crate::PluginHostEvent::NotificationSend { request_id, input }
                })
            });
    match result {
        Err(error) if error.as_engine().is_none() => Ok(JsPromise::reject(error, context)?.into()),
        other => other,
    }
}

fn daemon_request(
    context: &mut Context,
    build: impl FnOnce(u64) -> crate::PluginHostEvent,
) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let (promise, resolvers) = JsPromise::new_pending(context);
    let mut state = state.0.borrow_mut();
    if state.cleanup_invoked {
        return Err(JsNativeError::error()
            .with_message("Plugin is stopping")
            .into());
    }
    state.next_daemon_request += 1;
    let request_id = state.next_daemon_request;
    let event = build(request_id);
    let sink = state.daemon_sink.clone();
    if sink.is_none() && state.cleanup.is_some() {
        return Err(type_error("No daemon connected"));
    }
    state.daemon_pending.insert(request_id, resolvers);
    if let Some(sink) = sink {
        drop(state);
        sink(&event);
    } else {
        // Contributions may send before the owner has received Ready.
        state.startup_notifications.push(event);
    }
    Ok(promise.into())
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

pub(crate) fn unsupported_server_method(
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
