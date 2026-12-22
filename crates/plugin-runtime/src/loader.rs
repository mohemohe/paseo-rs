use crate::host::{
    HOST_PLUGIN, HOST_PLUGIN_JSX_RUNTIME, HOST_PLUGIN_SERVER, HOST_ZOD, host_module,
};
use crate::{RuntimeModuleGraph, RuntimeModuleSpecifier};
use boa_engine::module::{Module, ModuleLoader, ModuleRequest, Referrer};
use boa_engine::{Context, JsError, JsNativeError, JsResult, Source};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

const VIRTUAL_ROOT: &str = "/paseo-plugin";
const EXTENSIONS: &[&str] = &["ts", "tsx", "js", "jsx"];

/// Thread-local Boa module loader backed by the compiler-produced in-memory
/// graph. It never reads plugin JavaScript from disk at runtime.
pub(crate) struct PluginModuleLoader {
    graph: RuntimeModuleGraph,
    cache: RefCell<HashMap<String, Module>>,
}

impl PluginModuleLoader {
    pub fn new(graph: RuntimeModuleGraph) -> Self {
        Self {
            graph,
            cache: RefCell::new(HashMap::new()),
        }
    }

    pub fn parse_entry(&self, context: &mut Context) -> JsResult<Module> {
        self.parse_local_module(&self.graph.entry.clone(), context)
    }

    fn parse_local_module(&self, key: &str, context: &mut Context) -> JsResult<Module> {
        let cache_key = format!("local:{key}");
        if let Some(module) = self.cache.borrow().get(&cache_key) {
            return Ok(module.clone());
        }
        let Some(compiled) = self.graph.modules.get(key) else {
            return Err(module_error(format!(
                "compiled plugin module {key:?} is absent from the server graph"
            )));
        };
        let path = virtual_path(key);
        let normalized =
            paseo_plugin_compiler::normalize_module_source_for_boa(compiled.source.as_str());
        let source = Source::from_bytes(normalized.as_str()).with_path(path.as_path());
        let module = Module::parse(source, None, context).map_err(|error| {
            module_error(format!(
                "failed to parse compiled plugin module {key:?}: {error}"
            ))
        })?;
        self.cache.borrow_mut().insert(cache_key, module.clone());
        Ok(module)
    }

    fn load_host_module(&self, specifier: &str, context: &mut Context) -> JsResult<Module> {
        let cache_key = format!("host:{specifier}");
        if let Some(module) = self.cache.borrow().get(&cache_key) {
            return Ok(module.clone());
        }
        let module = host_module(specifier, context)?;
        self.cache.borrow_mut().insert(cache_key, module.clone());
        Ok(module)
    }

    fn resolve_target(
        &self,
        referrer: &Referrer,
        specifier: &str,
    ) -> Result<RuntimeModuleSpecifier, JsError> {
        let referrer_key = referrer.path().and_then(local_key_from_path);
        if let Some(importer_key) = referrer_key.as_deref() {
            let importer = self.graph.modules.get(importer_key).ok_or_else(|| {
                module_error(format!(
                    "module importer {importer_key:?} is absent from the server graph"
                ))
            })?;
            if let Some(target) = importer.resolved_imports.get(specifier) {
                return Ok(target.clone());
            }
        }

        if is_implemented_host(specifier) {
            return Ok(RuntimeModuleSpecifier::Host(specifier.to_owned()));
        }

        if specifier.starts_with("./") || specifier.starts_with("../") {
            if let Some(importer_key) = referrer_key.as_deref()
                && let Some(target) = self.resolve_relative_fallback(importer_key, specifier)
            {
                return Ok(RuntimeModuleSpecifier::Local(target));
            }
            return Err(module_error(format!(
                "module resolution failed for {specifier:?}: relative import has no canonical target in the compiled graph"
            )));
        }

        Err(module_error(format!(
            "unsupported module {specifier:?}: exact host modules and compiler-resolved relative targets only"
        )))
    }

    fn resolve_relative_fallback(&self, importer: &str, specifier: &str) -> Option<String> {
        let base = lexical_join(importer, specifier)?;
        if has_extension(&base) {
            return self.graph.modules.contains_key(&base).then_some(base);
        }
        for extension in EXTENSIONS {
            let candidate = format!("{base}.{extension}");
            if self.graph.modules.contains_key(&candidate) {
                return Some(candidate);
            }
        }
        for extension in EXTENSIONS {
            let candidate = format!("{base}/index.{extension}");
            if self.graph.modules.contains_key(&candidate) {
                return Some(candidate);
            }
        }
        None
    }
}

impl ModuleLoader for PluginModuleLoader {
    fn load_imported_module(
        self: Rc<Self>,
        referrer: Referrer,
        request: ModuleRequest,
        context: &RefCell<&mut Context>,
    ) -> impl Future<Output = JsResult<Module>> {
        let result = (|| {
            if !request.attributes().is_empty() {
                return Err(module_error(
                    "import attributes are unsupported in the plugin server runtime",
                ));
            }
            let specifier = request.specifier().to_std_string_escaped();
            let target = self.resolve_target(&referrer, &specifier)?;
            let context = &mut context.borrow_mut();
            match target {
                RuntimeModuleSpecifier::Local(key) => self.parse_local_module(&key, context),
                RuntimeModuleSpecifier::Host(specifier) => {
                    self.load_host_module(&specifier, context)
                }
            }
        })();

        async { result }
    }
}

fn is_implemented_host(specifier: &str) -> bool {
    matches!(
        specifier,
        HOST_PLUGIN | HOST_PLUGIN_SERVER | HOST_PLUGIN_JSX_RUNTIME | HOST_ZOD
    )
}

fn virtual_path(key: &str) -> PathBuf {
    PathBuf::from(format!("{VIRTUAL_ROOT}/{key}"))
}

fn local_key_from_path(path: &Path) -> Option<String> {
    let normalized = path.to_string_lossy().replace('\\', "/");
    normalized
        .strip_prefix(VIRTUAL_ROOT)
        .and_then(|rest| rest.strip_prefix('/'))
        .map(str::to_owned)
}

fn lexical_join(importer: &str, specifier: &str) -> Option<String> {
    let mut parts = importer
        .split('/')
        .take(importer.split('/').count().saturating_sub(1))
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    for part in specifier.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part.to_owned()),
        }
    }
    Some(parts.join("/"))
}

fn has_extension(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .is_some_and(|(_, extension)| !extension.is_empty())
}

fn module_error(message: impl Into<String>) -> JsError {
    JsNativeError::typ().with_message(message.into()).into()
}
