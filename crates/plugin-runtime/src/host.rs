use crate::{PluginLogSink, PluginLogStream, PluginSchemaShape, RpcMethodDescriptor};
use boa_engine::module::{Module, SyntheticModule, SyntheticModuleInitializer};
use boa_engine::object::builtins::{JsArray, JsFunction, JsPromise, JsUint8Array};
use boa_engine::object::{JsObject, ObjectInitializer};
use boa_engine::property::{Attribute, PropertyKey};
use boa_engine::{
    Context, Finalize, JsData, JsError, JsNativeError, JsResult, JsString, JsSymbol, JsValue,
    NativeFunction, Trace, js_string,
};
use paseo_protocol::DaemonPermission;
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
    pub permissions: Vec<DaemonPermission>,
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
    /// IDs registered through `registerSettings`.
    pub settings: std::collections::BTreeSet<String>,
    /// `<paseo_home>/plugin-settings/<pluginId>`; registration fails without it.
    pub settings_directory: Option<PathBuf>,
    /// Lazily created `register` function of `settings.js`.
    settings_store: Option<JsFunction>,
    pub provider_metadata: Vec<crate::PluginProviderMetadata>,
    pub usage_source_metadata: Vec<crate::PluginUsageSourceMetadata>,
    pub tunnel_provider_metadata: Vec<crate::PluginTunnelProviderMetadata>,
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
    paseo_factory: Option<JsFunction>,
    pub server_id: Option<String>,
    pub log_sink: PluginLogSink,
}

impl PluginHostState {
    pub fn new(plugin_id: String, log_sink: PluginLogSink) -> Self {
        Self {
            plugin_id,
            registrations: BTreeMap::new(),
            settings: std::collections::BTreeSet::new(),
            settings_directory: None,
            settings_store: None,
            provider_metadata: Vec::new(),
            usage_source_metadata: Vec::new(),
            tunnel_provider_metadata: Vec::new(),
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
            paseo_factory: None,
            server_id: None,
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
                permissions: registration.permissions.clone(),
            })
            .collect()
    }

    fn register_rpc(
        &mut self,
        name: String,
        input: PluginSchemaShape,
        output: PluginSchemaShape,
        subscription: bool,
        permissions: Vec<DaemonPermission>,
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
                permissions,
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
            &[
                "defineRpc",
                "defineSubscription",
                "defineSettings",
                "settingsRpc",
                "defineAttachmentSource",
            ],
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
    let define_rpc = NativeFunction::from_copy_closure(|_, args, context| {
        define_contract("RPC method", args, context)
    })
    .to_js_function(context.realm());
    module.set_export(&js_string!("defineRpc"), define_rpc.into())?;
    let define_subscription = NativeFunction::from_copy_closure(|_, args, context| {
        define_contract("subscription", args, context)
    })
    .to_js_function(context.realm());
    module.set_export(
        &js_string!("defineSubscription"),
        define_subscription.into(),
    )?;
    let define_settings =
        NativeFunction::from_copy_closure(define_settings).to_js_function(context.realm());
    module.set_export(&js_string!("defineSettings"), define_settings.into())?;
    let settings_rpc =
        NativeFunction::from_copy_closure(settings_rpc).to_js_function(context.realm());
    module.set_export(&js_string!("settingsRpc"), settings_rpc.into())?;
    let identity = NativeFunction::from_copy_closure(|_, args, _| {
        Ok(args.first().cloned().unwrap_or_else(JsValue::undefined))
    })
    .to_js_function(context.realm());
    module.set_export(&js_string!("defineAttachmentSource"), identity.into())?;
    Ok(())
}

fn define_settings(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let definition = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("defineSettings expects a definition object"))?;
    let id = definition
        .get(js_string!("id"), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .unwrap_or_default();
    if id.is_empty()
        || !id.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        || !id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
    {
        return Err(type_error("Invalid settings ID"));
    }
    let scope = definition
        .get(js_string!("scope"), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .unwrap_or_default();
    if scope != "host" && scope != "device" {
        return Err(type_error("Invalid settings scope"));
    }
    let version = definition
        .get(js_string!("version"), context)?
        .as_number()
        .filter(|value| value.is_finite() && *value >= 1.0 && value.fract() == 0.0);
    if version.is_none() {
        return Err(type_error("Invalid settings version"));
    }
    Ok(args.first().cloned().unwrap_or_else(JsValue::undefined))
}

fn settings_rpc(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = args
        .first()
        .and_then(JsValue::as_string)
        .ok_or_else(|| type_error("settingsRpc expects a settings ID"))?
        .to_std_string_escaped();
    let contract =
        |name: String, input: PluginSchemaShape, context: &mut Context| -> JsResult<JsValue> {
            let input_schema = create_zod_schema(input, context);
            let output_schema = create_zod_schema(PluginSchemaShape::Unknown, context);
            Ok(ObjectInitializer::new(context)
                .property(js_string!("name"), JsString::from(name), Attribute::all())
                .property(js_string!("input"), input_schema, Attribute::all())
                .property(js_string!("output"), output_schema, Attribute::all())
                .build()
                .into())
        };
    let read = contract(
        format!("settings.{id}.read"),
        PluginSchemaShape::Object {
            fields: BTreeMap::new(),
        },
        context,
    )?;
    let write = contract(
        format!("settings.{id}.write"),
        PluginSchemaShape::Object {
            fields: BTreeMap::from([
                ("revision".into(), PluginSchemaShape::String),
                ("values".into(), PluginSchemaShape::Unknown),
            ]),
        },
        context,
    )?;
    let reset = contract(
        format!("settings.{id}.reset"),
        PluginSchemaShape::Object {
            fields: BTreeMap::from([("revision".into(), PluginSchemaShape::String)]),
        },
        context,
    )?;
    Ok(ObjectInitializer::new(context)
        .property(js_string!("read"), read, Attribute::all())
        .property(js_string!("write"), write, Attribute::all())
        .property(js_string!("reset"), reset, Attribute::all())
        .build()
        .into())
}

const ZOD_EXPORTS: &[(&str, NativeFunctionCallback)] = &[
    ("object", z_object),
    ("strictObject", z_strict_object),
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
    ("discriminatedUnion", z_discriminated_union),
    ("record", z_record),
    ("partialRecord", z_partial_record),
    ("tuple", z_tuple),
    ("preprocess", z_preprocess),
    ("lazy", z_lazy),
    ("custom", z_custom),
    ("coerce", z_coerce),
    ("iso", z_iso),
    ("email", z_email),
    ("url", z_url),
    ("uuid", z_uuid),
    ("int", z_int_factory),
    ("json", z_json),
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
    loop {
        match base {
            PluginSchemaShape::Described { inner, .. }
            | PluginSchemaShape::Bounded { inner, .. }
            | PluginSchemaShape::Nullable { inner }
            | PluginSchemaShape::Optional { inner }
            | PluginSchemaShape::Default { inner, .. }
            | PluginSchemaShape::Catch { inner, .. }
            | PluginSchemaShape::Coerce { inner }
            | PluginSchemaShape::Trimmed { inner }
            | PluginSchemaShape::Lowercase { inner }
            | PluginSchemaShape::Uppercase { inner }
            | PluginSchemaShape::StringFormat { inner, .. }
            | PluginSchemaShape::Positive { inner }
            | PluginSchemaShape::Nonnegative { inner }
            | PluginSchemaShape::Negative { inner }
            | PluginSchemaShape::Finite { inner }
            | PluginSchemaShape::MultipleOf { inner, .. } => base = inner,
            _ => return base,
        }
    }
}

fn schema_base_cloned(mut shape: PluginSchemaShape) -> PluginSchemaShape {
    match schema_base(&mut shape) {
        PluginSchemaShape::Object { fields }
        | PluginSchemaShape::StrictObject { fields }
        | PluginSchemaShape::PassthroughObject { fields } => PluginSchemaShape::Object {
            fields: fields.clone(),
        },
        other => other.clone(),
    }
}

fn zod_object_fields(shape: &PluginSchemaShape) -> Option<BTreeMap<String, PluginSchemaShape>> {
    match schema_base_cloned(shape.clone()) {
        PluginSchemaShape::Object { fields } => Some(fields),
        _ => None,
    }
}

fn zod_fields_from_value(
    value: &JsValue,
    context: &mut Context,
) -> JsResult<BTreeMap<String, PluginSchemaShape>> {
    let Some(shape_object) = value.as_object() else {
        return Err(type_error("expected an object shape"));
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
    Ok(fields)
}

fn create_zod_schema(shape: PluginSchemaShape, context: &mut Context) -> JsObject {
    let mut schema = ObjectInitializer::with_native_data(ZodSchemaData { shape }, context);
    schema.function(
        NativeFunction::from_copy_closure(z_json_schema),
        js_string!("toJSONSchema"),
        0,
    );
    schema.function(
        NativeFunction::from_copy_closure(|this, _, ctx| {
            let shape = schema_shape_from_value(this).map_err(type_error)?;
            Ok(create_zod_schema(shape, ctx).into())
        }),
        js_string!("_clone"),
        0,
    );
    schema.function(
        NativeFunction::from_copy_closure(z_describe),
        js_string!("describe"),
        1,
    );
    schema.function(
        NativeFunction::from_copy_closure(|this, _, ctx| {
            let shape = schema_shape_from_value(this).map_err(type_error)?;
            Ok(create_zod_schema(shape, ctx).into())
        }),
        js_string!("refine"),
        2,
    );
    schema.function(
        NativeFunction::from_copy_closure(z_meta),
        js_string!("meta"),
        1,
    );
    schema.function(
        NativeFunction::from_copy_closure(z_meta),
        js_string!("brand"),
        1,
    );
    schema.function(
        NativeFunction::from_copy_closure(|this, _, ctx| {
            let shape = schema_shape_from_value(this).map_err(type_error)?;
            Ok(create_zod_schema(shape, ctx).into())
        }),
        js_string!("readonly"),
        0,
    );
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
    schema.function(
        NativeFunction::from_copy_closure(z_length),
        js_string!("length"),
        1,
    );
    schema.function(
        NativeFunction::from_copy_closure(z_nonempty),
        js_string!("nonempty"),
        0,
    );
    schema.function(
        NativeFunction::from_copy_closure(z_int),
        js_string!("int"),
        0,
    );
    for (name, function) in [
        ("positive", z_positive as NativeFunctionCallback),
        ("nonnegative", z_nonnegative),
        ("negative", z_negative),
        ("finite", z_finite),
        ("trim", z_trim),
        ("toLowerCase", z_lowercase),
        ("toUpperCase", z_uppercase),
        ("email", z_email_method),
        ("url", z_url_method),
        ("uuid", z_uuid_method),
        ("strict", z_strict),
        ("passthrough", z_passthrough),
        ("strip", z_strip),
        ("partial", z_partial),
        ("required", z_required),
    ] {
        schema.function(
            NativeFunction::from_copy_closure(function),
            JsString::from(name),
            0,
        );
    }
    for (name, function, length) in [
        ("multipleOf", z_multiple_of as NativeFunctionCallback, 1u32),
        ("regex", z_regex, 2),
        ("startsWith", z_starts_with, 1),
        ("endsWith", z_ends_with, 1),
        ("includes", z_includes, 1),
        ("default", z_default, 1),
        ("catch", z_catch, 1),
        ("extend", z_extend, 1),
        ("merge", z_merge, 1),
        ("pick", z_pick, 1),
        ("omit", z_omit, 1),
    ] {
        schema.function(
            NativeFunction::from_copy_closure(function),
            JsString::from(name),
            length as usize,
        );
    }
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

fn z_meta(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = schema_shape_from_value(this).map_err(type_error)?;
    Ok(create_zod_schema(shape, context).into())
}

fn z_length(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let length = args
        .first()
        .and_then(JsValue::as_number)
        .filter(|n| n.is_finite() && *n >= 0.0 && n.fract() == 0.0)
        .ok_or_else(|| type_error("expected a nonnegative integer length"))?;
    let inner = Box::new(schema_shape_from_value(this).map_err(type_error)?);
    let n = serde_json::Number::from(length as i64);
    Ok(create_zod_schema(
        PluginSchemaShape::Bounded {
            inner,
            min: Some(n.clone()),
            max: Some(n),
        },
        context,
    )
    .into())
}

fn z_nonempty(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let inner = Box::new(schema_shape_from_value(this).map_err(type_error)?);
    Ok(create_zod_schema(
        PluginSchemaShape::Bounded {
            inner,
            min: Some(serde_json::Number::from(1)),
            max: None,
        },
        context,
    )
    .into())
}

fn wrap_zod(
    this: &JsValue,
    context: &mut Context,
    build: impl FnOnce(Box<PluginSchemaShape>) -> PluginSchemaShape,
) -> JsResult<JsValue> {
    let inner = Box::new(schema_shape_from_value(this).map_err(type_error)?);
    Ok(create_zod_schema(build(inner), context).into())
}

fn z_positive(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    wrap_zod(this, context, |inner| PluginSchemaShape::Positive { inner })
}
fn z_nonnegative(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    wrap_zod(this, context, |inner| PluginSchemaShape::Nonnegative {
        inner,
    })
}
fn z_negative(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    wrap_zod(this, context, |inner| PluginSchemaShape::Negative { inner })
}
fn z_finite(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    wrap_zod(this, context, |inner| PluginSchemaShape::Finite { inner })
}
fn z_trim(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    wrap_zod(this, context, |inner| PluginSchemaShape::Trimmed { inner })
}
fn z_lowercase(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    wrap_zod(this, context, |inner| PluginSchemaShape::Lowercase {
        inner,
    })
}
fn z_uppercase(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    wrap_zod(this, context, |inner| PluginSchemaShape::Uppercase {
        inner,
    })
}
fn z_format(
    this: &JsValue,
    context: &mut Context,
    format: crate::StringFormat,
) -> JsResult<JsValue> {
    wrap_zod(this, context, |inner| PluginSchemaShape::StringFormat {
        inner,
        format,
    })
}
fn z_email_method(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    z_format(this, context, crate::StringFormat::Email)
}
fn z_url_method(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    z_format(this, context, crate::StringFormat::Url)
}
fn z_uuid_method(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    z_format(this, context, crate::StringFormat::Uuid)
}

fn z_multiple_of(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let value = args
        .first()
        .and_then(JsValue::as_number)
        .filter(|n| n.is_finite() && *n > 0.0)
        .and_then(serde_json::Number::from_f64)
        .ok_or_else(|| type_error("multipleOf expects a positive finite number"))?;
    wrap_zod(this, context, |inner| PluginSchemaShape::MultipleOf {
        inner,
        value,
    })
}

fn z_regex(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let pattern = match args.first() {
        Some(value) if value.is_string() => value.as_string().unwrap().to_std_string_escaped(),
        Some(value) => value
            .as_object()
            .and_then(|object| object.get(js_string!("source"), context).ok())
            .and_then(|source| source.as_string().map(|s| s.to_std_string_escaped()))
            // Boa puts a backslash before every `/` of the source, even one the literal
            // already escaped, so `\/` would otherwise come back as `\\/`.
            .map(|source| source.replace(r"\/", "/"))
            .ok_or_else(|| type_error("regex expects a pattern string or RegExp"))?,
        None => return Err(type_error("regex expects a pattern")),
    };
    z_format(this, context, crate::StringFormat::Regex { pattern })
}

fn z_starts_with(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let prefix = args
        .first()
        .and_then(JsValue::as_string)
        .ok_or_else(|| type_error("startsWith expects a string"))?
        .to_std_string_escaped();
    z_format(this, context, crate::StringFormat::StartsWith { prefix })
}
fn z_ends_with(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let suffix = args
        .first()
        .and_then(JsValue::as_string)
        .ok_or_else(|| type_error("endsWith expects a string"))?
        .to_std_string_escaped();
    z_format(this, context, crate::StringFormat::EndsWith { suffix })
}
fn z_includes(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let substring = args
        .first()
        .and_then(JsValue::as_string)
        .ok_or_else(|| type_error("includes expects a string"))?
        .to_std_string_escaped();
    z_format(this, context, crate::StringFormat::Includes { substring })
}

fn z_default(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let value = if let Some(function) = value.as_callable() {
        function.call(&JsValue::undefined(), &[], context)?
    } else {
        value
    };
    let json = value.to_json(context)?.unwrap_or(serde_json::Value::Null);
    wrap_zod(this, context, |inner| PluginSchemaShape::Default {
        inner,
        value: json,
    })
}
fn z_catch(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let value = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let json = value.to_json(context)?.unwrap_or(serde_json::Value::Null);
    wrap_zod(this, context, |inner| PluginSchemaShape::Catch {
        inner,
        value: json,
    })
}

fn z_strict(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = schema_shape_from_value(this).map_err(type_error)?;
    let Some(fields) = zod_object_fields(&shape) else {
        return Err(type_error("strict is only supported on object schemas"));
    };
    Ok(create_zod_schema(PluginSchemaShape::StrictObject { fields }, context).into())
}
fn z_passthrough(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = schema_shape_from_value(this).map_err(type_error)?;
    let Some(fields) = zod_object_fields(&shape) else {
        return Err(type_error(
            "passthrough is only supported on object schemas",
        ));
    };
    Ok(create_zod_schema(PluginSchemaShape::PassthroughObject { fields }, context).into())
}
fn z_strip(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = schema_shape_from_value(this).map_err(type_error)?;
    let Some(fields) = zod_object_fields(&shape) else {
        return Err(type_error("strip is only supported on object schemas"));
    };
    Ok(create_zod_schema(PluginSchemaShape::Object { fields }, context).into())
}
fn z_extend(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = schema_shape_from_value(this).map_err(type_error)?;
    let Some(mut fields) = zod_object_fields(&shape) else {
        return Err(type_error("extend is only supported on object schemas"));
    };
    let extra = args
        .first()
        .ok_or_else(|| type_error("extend expects an object shape"))?;
    fields.extend(zod_fields_from_value(extra, context)?);
    Ok(create_zod_schema(PluginSchemaShape::Object { fields }, context).into())
}
fn z_merge(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = schema_shape_from_value(this).map_err(type_error)?;
    let Some(mut fields) = zod_object_fields(&shape) else {
        return Err(type_error("merge is only supported on object schemas"));
    };
    let other = args
        .first()
        .ok_or_else(|| type_error("merge expects an object schema"))?;
    let other_shape = schema_shape_from_value(other).map_err(type_error)?;
    let Some(other_fields) = zod_object_fields(&other_shape) else {
        return Err(type_error("merge expects an object schema"));
    };
    fields.extend(other_fields);
    Ok(create_zod_schema(PluginSchemaShape::Object { fields }, context).into())
}
fn z_keys(args: &[JsValue], context: &mut Context) -> JsResult<Vec<String>> {
    let array = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("expected an array of keys"))?;
    let array = JsArray::from_object(array)?;
    let mut keys = Vec::new();
    for index in 0..array.length(context)? {
        let key = array.get(index, context)?;
        keys.push(
            key.as_string()
                .ok_or_else(|| type_error("keys must be strings"))?
                .to_std_string_escaped(),
        );
    }
    Ok(keys)
}
fn z_pick(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = schema_shape_from_value(this).map_err(type_error)?;
    let Some(fields) = zod_object_fields(&shape) else {
        return Err(type_error("pick is only supported on object schemas"));
    };
    let keys = z_keys(args, context)?;
    let fields = fields
        .into_iter()
        .filter(|(name, _)| keys.contains(name))
        .collect();
    Ok(create_zod_schema(PluginSchemaShape::Object { fields }, context).into())
}
fn z_omit(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = schema_shape_from_value(this).map_err(type_error)?;
    let Some(fields) = zod_object_fields(&shape) else {
        return Err(type_error("omit is only supported on object schemas"));
    };
    let keys = z_keys(args, context)?;
    let fields = fields
        .into_iter()
        .filter(|(name, _)| !keys.contains(name))
        .collect();
    Ok(create_zod_schema(PluginSchemaShape::Object { fields }, context).into())
}
fn z_partial(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = schema_shape_from_value(this).map_err(type_error)?;
    let Some(fields) = zod_object_fields(&shape) else {
        return Err(type_error("partial is only supported on object schemas"));
    };
    let fields = fields
        .into_iter()
        .map(|(name, field)| {
            let field = match field {
                PluginSchemaShape::Optional { .. } => field,
                other => PluginSchemaShape::Optional {
                    inner: Box::new(other),
                },
            };
            (name, field)
        })
        .collect();
    Ok(create_zod_schema(PluginSchemaShape::Object { fields }, context).into())
}
fn z_required(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = schema_shape_from_value(this).map_err(type_error)?;
    let Some(fields) = zod_object_fields(&shape) else {
        return Err(type_error("required is only supported on object schemas"));
    };
    let fields = fields
        .into_iter()
        .map(|(name, field)| {
            let field = match field {
                PluginSchemaShape::Optional { inner } => *inner,
                PluginSchemaShape::Default { inner, .. } => *inner,
                other => other,
            };
            (name, field)
        })
        .collect();
    Ok(create_zod_schema(PluginSchemaShape::Object { fields }, context).into())
}

fn z_record(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (key, value) = match args {
        [key, value] => (
            Box::new(schema_shape_from_value(key).map_err(type_error)?),
            Box::new(schema_shape_from_value(value).map_err(type_error)?),
        ),
        [value] => (
            Box::new(PluginSchemaShape::String),
            Box::new(schema_shape_from_value(value).map_err(type_error)?),
        ),
        _ => {
            return Err(type_error(
                "z.record expects a value schema or key and value schemas",
            ));
        }
    };
    Ok(create_zod_schema(PluginSchemaShape::Record { key, value }, context).into())
}

fn z_partial_record(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let [key, value] = args else {
        return Err(type_error("z.partialRecord expects key and value schemas"));
    };
    let key = Box::new(schema_shape_from_value(key).map_err(type_error)?);
    let value = Box::new(PluginSchemaShape::Optional {
        inner: Box::new(schema_shape_from_value(value).map_err(type_error)?),
    });
    Ok(create_zod_schema(PluginSchemaShape::Record { key, value }, context).into())
}

fn z_tuple(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let array = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("z.tuple expects an array of schemas"))?;
    let array = JsArray::from_object(array)?;
    let mut items = Vec::new();
    for index in 0..array.length(context)? {
        let item = array.get(index, context)?;
        items.push(schema_shape_from_value(&item).map_err(type_error)?);
    }
    Ok(create_zod_schema(PluginSchemaShape::Tuple { items }, context).into())
}

fn z_discriminated_union(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let options_value = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    let array = options_value
        .as_object()
        .ok_or_else(|| type_error("z.discriminatedUnion expects an array of schemas"))?;
    let array = JsArray::from_object(array)?;
    let mut options = Vec::new();
    for index in 0..array.length(context)? {
        let option = array.get(index, context)?;
        options.push(schema_shape_from_value(&option).map_err(type_error)?);
    }
    Ok(create_zod_schema(PluginSchemaShape::Union { options }, context).into())
}

fn z_preprocess(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let schema = args
        .get(1)
        .ok_or_else(|| type_error("z.preprocess expects a schema"))?;
    let shape = schema_shape_from_value(schema).map_err(type_error)?;
    Ok(create_zod_schema(shape, context).into())
}

fn z_lazy(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(PluginSchemaShape::Unknown, context).into())
}

fn z_custom(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(PluginSchemaShape::Unknown, context).into())
}

fn z_json(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(PluginSchemaShape::Unknown, context).into())
}

fn z_coerce(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let make = |inner: PluginSchemaShape, context: &mut Context| -> JsResult<JsValue> {
        Ok(create_zod_schema(
            PluginSchemaShape::Coerce {
                inner: Box::new(inner),
            },
            context,
        )
        .into())
    };
    let number = NativeFunction::from_copy_closure(|_, _, context| {
        Ok(create_zod_schema(
            PluginSchemaShape::Coerce {
                inner: Box::new(PluginSchemaShape::Number),
            },
            context,
        )
        .into())
    })
    .to_js_function(context.realm());
    let string = NativeFunction::from_copy_closure(|_, _, context| {
        Ok(create_zod_schema(
            PluginSchemaShape::Coerce {
                inner: Box::new(PluginSchemaShape::String),
            },
            context,
        )
        .into())
    })
    .to_js_function(context.realm());
    let boolean = NativeFunction::from_copy_closure(|_, _, context| {
        Ok(create_zod_schema(
            PluginSchemaShape::Coerce {
                inner: Box::new(PluginSchemaShape::Boolean),
            },
            context,
        )
        .into())
    })
    .to_js_function(context.realm());
    let date = NativeFunction::from_copy_closure(|_, _, context| {
        Ok(create_zod_schema(
            PluginSchemaShape::Coerce {
                inner: Box::new(PluginSchemaShape::String),
            },
            context,
        )
        .into())
    })
    .to_js_function(context.realm());
    let object = ObjectInitializer::new(context)
        .property(js_string!("number"), number, Attribute::all())
        .property(js_string!("string"), string, Attribute::all())
        .property(js_string!("boolean"), boolean, Attribute::all())
        .property(js_string!("date"), date, Attribute::all())
        .build();
    let _ = make;
    Ok(object.into())
}

fn z_iso(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let make = |format: crate::StringFormat, context: &mut Context| -> JsResult<JsValue> {
        Ok(create_zod_schema(
            PluginSchemaShape::StringFormat {
                inner: Box::new(PluginSchemaShape::String),
                format,
            },
            context,
        )
        .into())
    };
    let datetime = NativeFunction::from_copy_closure(|_, _, context| {
        Ok(create_zod_schema(
            PluginSchemaShape::StringFormat {
                inner: Box::new(PluginSchemaShape::String),
                format: crate::StringFormat::DateTime,
            },
            context,
        )
        .into())
    })
    .to_js_function(context.realm());
    let date = NativeFunction::from_copy_closure(|_, _, context| {
        Ok(create_zod_schema(
            PluginSchemaShape::StringFormat {
                inner: Box::new(PluginSchemaShape::String),
                format: crate::StringFormat::Date,
            },
            context,
        )
        .into())
    })
    .to_js_function(context.realm());
    let time = NativeFunction::from_copy_closure(|_, _, context| {
        Ok(create_zod_schema(
            PluginSchemaShape::StringFormat {
                inner: Box::new(PluginSchemaShape::String),
                format: crate::StringFormat::Time,
            },
            context,
        )
        .into())
    })
    .to_js_function(context.realm());
    let object = ObjectInitializer::new(context)
        .property(js_string!("datetime"), datetime, Attribute::all())
        .property(js_string!("date"), date, Attribute::all())
        .property(js_string!("time"), time, Attribute::all())
        .build();
    let _ = make;
    Ok(object.into())
}

fn z_email(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(
        PluginSchemaShape::StringFormat {
            inner: Box::new(PluginSchemaShape::String),
            format: crate::StringFormat::Email,
        },
        context,
    )
    .into())
}
fn z_url(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(
        PluginSchemaShape::StringFormat {
            inner: Box::new(PluginSchemaShape::String),
            format: crate::StringFormat::Url,
        },
        context,
    )
    .into())
}
fn z_uuid(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(
        PluginSchemaShape::StringFormat {
            inner: Box::new(PluginSchemaShape::String),
            format: crate::StringFormat::Uuid,
        },
        context,
    )
    .into())
}
fn z_int_factory(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(create_zod_schema(PluginSchemaShape::Integer, context).into())
}

fn z_strict_object(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let shape = args.first().cloned().unwrap_or_else(JsValue::undefined);
    let fields = zod_fields_from_value(&shape, context)?;
    Ok(create_zod_schema(PluginSchemaShape::StrictObject { fields }, context).into())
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
        .cloned()
        .ok_or_else(|| type_error("z.literal expects a JSON scalar"))?;
    if let Some(array) = value.as_object().filter(|object| object.is_array()) {
        let array = JsArray::from_object(array)?;
        let mut options = Vec::new();
        for index in 0..array.length(context)? {
            let item = array.get(index, context)?;
            let item = item
                .to_json(context)?
                .ok_or_else(|| type_error("z.literal expects JSON values"))?;
            options.push(PluginSchemaShape::Literal { value: item });
        }
        return Ok(create_zod_schema(PluginSchemaShape::Union { options }, context).into());
    }
    let value = value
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

/// The permissions a contract names, or the default.
fn contract_permissions(
    kind: &str,
    name: &str,
    contract: &JsObject,
    context: &mut Context,
) -> JsResult<Vec<DaemonPermission>> {
    let named = contract.get(js_string!("permissions"), context)?;
    if named.is_undefined() {
        return Ok(crate::bundle::default_permissions());
    }
    let array = named
        .as_object()
        .and_then(|object| JsArray::from_object(object).ok());
    let named = match array {
        Some(array) => {
            let mut named = Vec::new();
            for index in 0..array.length(context)? {
                named.push(array.get(index, context)?);
            }
            named
        }
        None => vec![named],
    };
    if named.is_empty() {
        return Err(type_error(format!(
            "Invalid plugin {kind} permissions for {name}: expected at least one permission"
        )));
    }
    let mut permissions = Vec::new();
    for value in named {
        let permission = value
            .as_string()
            .map(|text| serde_json::Value::String(text.to_std_string_escaped()))
            .and_then(|text| serde_json::from_value(text).ok());
        let Some(permission) = permission else {
            let value = value.to_string(context)?.to_std_string_escaped();
            return Err(type_error(format!(
                "Invalid plugin {kind} permission for {name}: {value}"
            )));
        };
        if !permissions.contains(&permission) {
            permissions.push(permission);
        }
    }
    Ok(permissions)
}

/// `kind` is `RPC method` or `subscription`.
fn define_contract(kind: &str, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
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
            "Invalid plugin {kind}: {original_name}"
        )));
    }
    contract_permissions(kind, &normalized_name, &definition_object, context)?;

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

    let kind = if subscription {
        "subscription"
    } else {
        "RPC method"
    };
    let permissions = contract_permissions(kind, &normalized_name, &contract_object, context)?;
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
        .register_rpc(
            normalized_name,
            input,
            output,
            subscription,
            permissions,
            handler,
        )
        .map_err(type_error)?;
    Ok(JsValue::undefined())
}

fn settings_error(message: impl Into<String>) -> JsError {
    JsNativeError::error().with_message(message.into()).into()
}

fn settings_directory(context: &mut Context) -> JsResult<PathBuf> {
    let state = HostStateHandle::get(context)?;
    let directory = state.0.borrow().settings_directory.clone();
    directory.ok_or_else(|| settings_error("Plugin settings storage is unavailable"))
}

fn settings_string_arg(args: &[JsValue], index: usize) -> JsResult<String> {
    args.get(index)
        .and_then(JsValue::as_string)
        .map(|value| value.to_std_string_escaped())
        .ok_or_else(|| type_error("Invalid plugin settings storage call"))
}

/// `settings.js` native: `{raw, revision}` of `<directory>/<id>.json`.
fn settings_stored(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = settings_string_arg(args, 0)?;
    let directory = settings_directory(context)?;
    let stored = crate::settings::read_stored(&directory, &id)
        .map_err(|error| settings_error(error.to_string()))?;
    let raw = stored
        .raw
        .map_or_else(JsValue::null, |raw| JsString::from(raw.as_str()).into());
    Ok(ObjectInitializer::new(context)
        .property(js_string!("raw"), raw, Attribute::all())
        .property(
            js_string!("revision"),
            JsString::from(stored.revision.as_str()),
            Attribute::all(),
        )
        .build()
        .into())
}

/// `settings.js` native: atomically writes the envelope and returns its revision.
fn settings_persist(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = settings_string_arg(args, 0)?;
    let raw = settings_string_arg(args, 1)?;
    let directory = settings_directory(context)?;
    let revision = crate::settings::persist(&directory, &id, &raw)
        .map_err(|error| settings_error(error.to_string()))?;
    Ok(JsString::from(revision.as_str()).into())
}

/// `settings.js` native: tells the daemon that a settings file changed.
fn settings_changed(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let settings_id = settings_string_arg(args, 0)?;
    let event = crate::PluginHostEvent::SettingsChanged { settings_id };
    let state = HostStateHandle::get(context)?;
    let sink = {
        let mut state = state.0.borrow_mut();
        let sink = state.daemon_sink.clone();
        if sink.is_none() {
            // Contributions and their timers may write before the owner connects.
            state.startup_notifications.push(event.clone());
        }
        sink
    };
    if let Some(sink) = sink {
        sink(&event);
    }
    Ok(JsValue::undefined())
}

fn settings_register_function(context: &mut Context) -> JsResult<JsFunction> {
    let state = HostStateHandle::get(context)?;
    if let Some(register) = state.0.borrow().settings_store.clone() {
        return Ok(register);
    }
    let factory = context.eval(boa_engine::Source::from_bytes(include_str!("settings.js")))?;
    let factory = factory
        .as_callable()
        .ok_or_else(|| type_error("plugin settings store factory is not callable"))?;
    let stored = NativeFunction::from_copy_closure(settings_stored).to_js_function(context.realm());
    let persist =
        NativeFunction::from_copy_closure(settings_persist).to_js_function(context.realm());
    let changed =
        NativeFunction::from_copy_closure(settings_changed).to_js_function(context.realm());
    let register = factory.call(
        &JsValue::undefined(),
        &[stored.into(), persist.into(), changed.into()],
        context,
    )?;
    let register = register
        .as_object()
        .and_then(JsFunction::from_object)
        .ok_or_else(|| type_error("plugin settings store factory returned no register function"))?;
    state.0.borrow_mut().settings_store = Some(register.clone());
    Ok(register)
}

fn server_register_settings(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    // Upstream plugin-process.ts refuses before validating the definition.
    settings_directory(context)?;
    define_settings(&JsValue::undefined(), args, context)?;
    let definition = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("registerSettings expects a definition object"))?;
    let id = definition
        .get(js_string!("id"), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .ok_or_else(|| type_error("Invalid settings ID"))?;
    let scope = definition
        .get(js_string!("scope"), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .unwrap_or_default();
    if scope != "host" {
        return Err(settings_error("Device settings belong to the client"));
    }
    let state = HostStateHandle::get(context)?;
    if state.0.borrow().settings.contains(&id) {
        return Err(settings_error(format!("Duplicate settings: {id}")));
    }
    let register = settings_register_function(context)?;
    let handlers = register.call(&JsValue::undefined(), &[definition.into()], context)?;
    let handlers = handlers
        .as_object()
        .ok_or_else(|| type_error("plugin settings store returned no handlers"))?;
    let mut handler = |name: &str| -> JsResult<JsFunction> {
        handlers
            .get(JsString::from(name), context)?
            .as_object()
            .and_then(JsFunction::from_object)
            .ok_or_else(|| type_error(format!("plugin settings store returned no {name} handler")))
    };
    let read = handler("read")?;
    let write = handler("write")?;
    let reset = handler("reset")?;
    let settings = handlers.get(js_string!("settings"), context)?;
    let mut state = state.0.borrow_mut();
    state.settings.insert(id.clone());
    // Input contracts match upstream settingsRpc(id).
    for (name, input, handler) in [
        ("read", PluginSchemaShape::Unknown, read),
        (
            "write",
            PluginSchemaShape::Object {
                fields: BTreeMap::from([
                    ("revision".into(), PluginSchemaShape::String),
                    ("values".into(), PluginSchemaShape::Unknown),
                ]),
            },
            write,
        ),
        (
            "reset",
            PluginSchemaShape::Object {
                fields: BTreeMap::from([("revision".into(), PluginSchemaShape::String)]),
            },
            reset,
        ),
    ] {
        state
            .register_rpc(
                format!("settings.{id}.{name}"),
                input,
                PluginSchemaShape::Unknown,
                false,
                crate::bundle::default_permissions(),
                handler,
            )
            .map_err(type_error)?;
    }
    Ok(settings)
}

fn optional_json_string(
    object: &JsObject,
    name: &str,
    context: &mut Context,
) -> JsResult<Option<String>> {
    let value = object.get(JsString::from(name), context)?;
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    Ok(value.as_string().map(|value| value.to_std_string_escaped()))
}

fn server_register_provider(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let provider = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("registerProvider expects a provider object"))?;
    let id = provider
        .get(js_string!("id"), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| type_error("Invalid plugin provider ID"))?;
    let label = provider
        .get(js_string!("label"), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| type_error(format!("Plugin provider {id} requires a label")))?;
    let connect = provider.get(js_string!("connect"), context)?;
    if connect
        .as_object()
        .and_then(JsFunction::from_object)
        .is_none()
    {
        return Err(type_error(format!(
            "Plugin provider {id} must implement connect()"
        )));
    }
    let mut metadata = crate::PluginProviderMetadata {
        id: id.clone(),
        label,
        description: optional_json_string(&provider, "description", context)?,
        icon: optional_json_string(&provider, "icon", context)?,
        docs_url: optional_json_string(&provider, "docsUrl", context)?,
        requires_configuration: None,
        catalog_refresh: optional_json_string(&provider, "catalogRefresh", context)?,
        has_catalog_cache_key: provider
            .get(js_string!("getCatalogCacheKey"), context)?
            .as_object()
            .and_then(JsFunction::from_object)
            .is_some(),
        has_status: provider
            .get(js_string!("status"), context)?
            .as_object()
            .and_then(JsFunction::from_object)
            .is_some(),
        installation: None,
        command: None,
        launch_wrap: None,
        authentication: None,
        instance: None,
    };
    let requires = provider.get(js_string!("requiresConfiguration"), context)?;
    if !requires.is_undefined() && !requires.is_null() {
        metadata.requires_configuration = Some(requires.to_boolean());
    }
    let launch_wrap = provider.get(js_string!("launchWrap"), context)?;
    if !launch_wrap.is_undefined() && !launch_wrap.is_null() {
        metadata.launch_wrap = Some(launch_wrap.to_boolean());
    }
    let command = provider.get(js_string!("command"), context)?;
    if let Some(array) = command.as_object().filter(|object| object.is_array()) {
        let length = array
            .get(js_string!("length"), context)?
            .to_length(context)?;
        let mut parts = Vec::new();
        for index in 0..length {
            if let Some(part) = array.get(index, context)?.as_string() {
                parts.push(part.to_std_string_escaped());
            }
        }
        metadata.command = Some(parts);
    }
    if let Some(installation) = provider
        .get(js_string!("installation"), context)?
        .as_object()
    {
        let flag = |name: &str, context: &mut Context| -> JsResult<bool> {
            Ok(installation
                .get(JsString::from(name), context)?
                .as_object()
                .and_then(JsFunction::from_object)
                .is_some())
        };
        metadata.installation = Some(crate::PluginProviderInstallationMetadata {
            install_url: optional_json_string(&installation, "installUrl", context)?,
            update_url: optional_json_string(&installation, "updateUrl", context)?,
            has_inspect: flag("inspect", context)?,
            has_check_for_updates: flag("checkForUpdates", context)?,
            has_update: Some(flag("update", context)?),
        });
    }
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    if state.provider_metadata.iter().any(|entry| entry.id == id) {
        return Err(type_error(format!("Duplicate plugin provider ID: {id}")));
    }
    state.provider_metadata.push(metadata);
    Ok(JsValue::undefined())
}

fn server_register_usage_source(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let source = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("registerUsageSource expects a source object"))?;
    let id = source
        .get(js_string!("id"), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| type_error("Invalid usage source ID"))?;
    let label = source
        .get(js_string!("label"), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| type_error(format!("Usage source {id} requires a label")))?;
    for name in ["discover", "fetch"] {
        if source
            .get(JsString::from(name), context)?
            .as_object()
            .and_then(JsFunction::from_object)
            .is_none()
        {
            return Err(type_error(format!(
                "Usage source {id} must implement {name}()"
            )));
        }
    }
    let string_list = |name: &str, context: &mut Context| -> JsResult<Option<Vec<String>>> {
        let value = source.get(JsString::from(name), context)?;
        let Some(array) = value.as_object().filter(|object| object.is_array()) else {
            return Ok(None);
        };
        let length = array
            .get(js_string!("length"), context)?
            .to_length(context)?;
        let mut items = Vec::new();
        for index in 0..length {
            if let Some(item) = array.get(index, context)?.as_string() {
                items.push(item.to_std_string_escaped());
            }
        }
        Ok(Some(items))
    };
    let cache_ttl_ms = source
        .get(js_string!("cacheTtlMs"), context)?
        .as_number()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| value as u64);
    let metadata = crate::PluginUsageSourceMetadata {
        id: id.clone(),
        label,
        provider: optional_json_string(&source, "provider", context)?,
        providers: string_list("providers", context)?,
        locator_env_keys: string_list("locatorEnvKeys", context)?,
        icon: optional_json_string(&source, "icon", context)?,
        refresh: optional_json_string(&source, "refresh", context)?,
        cache_ttl_ms,
    };
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    if state
        .usage_source_metadata
        .iter()
        .any(|entry| entry.id == id)
    {
        return Err(type_error(format!("Duplicate usage source ID: {id}")));
    }
    state.usage_source_metadata.push(metadata);
    Ok(JsValue::undefined())
}

fn server_register_tunnel_provider(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let provider = args
        .first()
        .and_then(JsValue::as_object)
        .ok_or_else(|| type_error("registerTunnelProvider expects a provider object"))?;
    let id = provider
        .get(js_string!("id"), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| type_error("Invalid tunnel provider ID"))?;
    let label = provider
        .get(js_string!("label"), context)?
        .as_string()
        .map(|value| value.to_std_string_escaped())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| type_error(format!("Tunnel provider {id} requires a label")))?;
    for name in ["status", "open"] {
        if provider
            .get(JsString::from(name), context)?
            .as_object()
            .and_then(JsFunction::from_object)
            .is_none()
        {
            return Err(type_error(format!(
                "Tunnel provider {id} must implement {name}()"
            )));
        }
    }
    let metadata = crate::PluginTunnelProviderMetadata {
        id: id.clone(),
        label,
        description: optional_json_string(&provider, "description", context)?,
        docs_url: optional_json_string(&provider, "docsUrl", context)?,
    };
    let state = HostStateHandle::get(context)?;
    let mut state = state.0.borrow_mut();
    if state
        .tunnel_provider_metadata
        .iter()
        .any(|entry| entry.id == id)
    {
        return Err(type_error(format!("Duplicate tunnel provider ID: {id}")));
    }
    state.tunnel_provider_metadata.push(metadata);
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
    for (name, function, length) in [
        (
            "registerSettings",
            server_register_settings as NativeFunctionCallback,
            1usize,
        ),
        ("registerProvider", server_register_provider, 1),
        ("registerUsageSource", server_register_usage_source, 1),
        ("registerTunnelProvider", server_register_tunnel_provider, 1),
        ("on", unsupported_server_method, 2),
        ("before", unsupported_server_method, 2),
    ] {
        server.function(
            NativeFunction::from_copy_closure(function),
            JsString::from(name),
            length,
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

/// `scope` is the call that the API is for.
fn create_paseo_api(context: &mut Context, scope: Option<u64>) -> JsObject {
    let agents_ref = NativeFunction::from_copy_closure(agent_ref).to_js_function(context.realm());
    let request = NativeFunction::from_copy_closure_with_captures(paseo_request, scope)
        .to_js_function(context.realm());
    let subscribe = NativeFunction::from_copy_closure_with_captures(paseo_subscribe, scope)
        .to_js_function(context.realm());
    let release = NativeFunction::from_copy_closure_with_captures(paseo_release, scope)
        .to_js_function(context.realm());
    let server_id = NativeFunction::from_copy_closure(|_, _, context| {
        let state = HostStateHandle::get(context)?;
        let id = state.0.borrow().server_id.clone();
        Ok(id.map_or_else(JsValue::undefined, |id| JsString::from(id).into()))
    })
    .to_js_function(context.realm());
    let state = HostStateHandle::get(context).expect("plugin host state is installed");
    let known = state.0.borrow().paseo_factory.clone();
    let factory = known.unwrap_or_else(|| {
        let factory = context
            .eval(boa_engine::Source::from_bytes(crate::SERVER_PASEO_JS))
            .expect("paseo API factory evaluates")
            .as_object()
            .and_then(JsFunction::from_object)
            .expect("paseo API factory is callable");
        state.0.borrow_mut().paseo_factory = Some(factory.clone());
        factory
    });
    let paseo = factory
        .call(
            &JsValue::undefined(),
            &[
                agents_ref.into(),
                request.into(),
                subscribe.into(),
                release.into(),
                scope.is_some().into(),
                server_id.into(),
            ],
            context,
        )
        .expect("paseo API factory succeeds");
    paseo
        .as_object()
        .expect("paseo API factory returns an object")
}

/// `caller` is `{account, origin, scope}`. Without it, the daemon itself calls. The second object
/// is the API of this call alone, to dispose of after the call.
pub(crate) fn create_handler_context(
    context: &mut Context,
    caller: Option<serde_json::Value>,
) -> Result<(JsObject, Option<JsObject>), crate::PluginError> {
    let mut caller = caller.unwrap_or_else(|| {
        serde_json::json!({
            "account": {"id": "system", "service": true, "label": "System",
                "permissions": [], "metadata": {}},
            "origin": {},
        })
    });
    let scope = caller["scope"].as_u64();
    let mut part = |name: &str| {
        JsValue::from_json(&caller[name].take(), context)
            .map_err(|error| crate::PluginError::transport(error.to_string()))
    };
    let (account, origin) = (part("account")?, part("origin")?);
    let state = HostStateHandle::get(context).expect("plugin host state is installed");
    let scoped = scope.map(|scope| create_paseo_api(context, Some(scope)));
    let cached = scoped
        .clone()
        .or_else(|| state.0.borrow().paseo_api.clone());
    let paseo = match cached {
        Some(paseo) => paseo,
        None => {
            let paseo = create_paseo_api(context, None);
            state.0.borrow_mut().paseo_api = Some(paseo.clone());
            paseo
        }
    };
    let object = ObjectInitializer::new(context)
        .property(js_string!("paseo"), paseo, Attribute::all())
        .property(js_string!("account"), account, Attribute::all())
        .property(js_string!("origin"), origin, Attribute::all())
        .build();
    Ok((object, scoped))
}

fn in_scope(scope: Option<u64>, event: crate::PluginHostEvent) -> crate::PluginHostEvent {
    match scope {
        Some(call) => crate::PluginHostEvent::Scoped {
            call,
            event: Box::new(event),
        },
        None => event,
    }
}

fn paseo_subscribe(
    _this: &JsValue,
    args: &[JsValue],
    scope: &Option<u64>,
    context: &mut Context,
) -> JsResult<JsValue> {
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
    let event = in_scope(
        *scope,
        crate::PluginHostEvent::PaseoSubscribe {
            request_id: subscription_id,
            method,
            payload,
        },
    );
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

fn paseo_release(
    _this: &JsValue,
    args: &[JsValue],
    scope: &Option<u64>,
    context: &mut Context,
) -> JsResult<JsValue> {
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
        let event = crate::PluginHostEvent::PaseoRelease { subscription_id };
        sink(&in_scope(*scope, event));
    }
    Ok(JsValue::undefined())
}

fn paseo_request(
    _this: &JsValue,
    args: &[JsValue],
    scope: &Option<u64>,
    context: &mut Context,
) -> JsResult<JsValue> {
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
        timeline_request(context, |request_id| {
            let event = crate::PluginHostEvent::PaseoCall {
                request_id,
                method,
                payload,
            };
            in_scope(*scope, event)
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
