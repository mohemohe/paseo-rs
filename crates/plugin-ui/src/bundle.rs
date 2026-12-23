use crate::host::CLIENT_REQUIRE_HOSTS;
use paseo_plugin_compiler::{CompiledPlugin, ContentHash, ModuleSpecifier, emit_client_bundle};
use paseo_plugin_runtime::{
    PluginError, RuntimeCompiledModule, RuntimeModuleGraph, RuntimeModuleSpecifier,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;

const LEGACY_FORMAT: &str = "paseo-rs.module-graph.v1";

/// Serializable mirror of the compiler's client module graph. This is the
/// owned representation that crosses into the dedicated Boa thread.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientPluginBundle {
    pub plugin_id: String,
    pub client: RuntimeModuleGraph,
}

impl ClientPluginBundle {
    /// Decode the client part of a catalog entry. The caller supplies the
    /// plugin id separately, as it comes from the catalog envelope.
    pub fn from_catalog_source(raw: &str) -> Result<RuntimeModuleGraph, String> {
        if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(raw) {
            let format = value
                .get("format")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if format != LEGACY_FORMAT {
                return Err(format!(
                    "Unsupported plugin client bundle format {format:?}"
                ));
            }
            let graph = value
                .get_mut("graph")
                .ok_or_else(|| "Plugin client bundle does not contain a module graph".to_owned())?;
            return serde_json::from_value(graph.take())
                .map_err(|error| format!("Plugin client module graph is invalid: {error}"));
        }
        if raw.trim().is_empty() {
            return Err("Plugin client bundle is empty".to_owned());
        }
        Ok(factory_graph(raw))
    }

    pub fn from_compiled(plugin: &CompiledPlugin) -> Result<Self, PluginError> {
        let client = plugin.client.as_ref().ok_or_else(|| {
            PluginError::invalid_bundle("compiled plugin does not contain a client module graph")
        })?;
        if client.uses_commonjs() || client.has_dependencies() {
            let bundle = emit_client_bundle(client)
                .map_err(|error| PluginError::invalid_bundle(error.to_string()))?;
            return Ok(Self {
                plugin_id: plugin.manifest.id.to_string(),
                client: factory_graph(&bundle),
            });
        }
        let entry = match &client.entry {
            ModuleSpecifier::Local(path) => path.clone(),
            ModuleSpecifier::Host(specifier) => {
                return Err(PluginError::invalid_bundle(format!(
                    "client entry is host specifier {specifier:?}; expected a local module"
                )));
            }
        };

        let mut modules = BTreeMap::new();
        for (specifier, module) in &client.modules {
            let ModuleSpecifier::Local(path) = specifier else {
                return Err(PluginError::invalid_bundle(format!(
                    "client module graph contains non-local key {}",
                    specifier.as_str()
                )));
            };
            let resolved_imports = module
                .resolved_imports
                .iter()
                .map(|(specifier, target)| {
                    (
                        specifier.clone(),
                        match target {
                            ModuleSpecifier::Local(path) => {
                                RuntimeModuleSpecifier::Local(path.clone())
                            }
                            ModuleSpecifier::Host(specifier) => {
                                RuntimeModuleSpecifier::Host(specifier.clone())
                            }
                        },
                    )
                })
                .collect();
            modules.insert(
                path.clone(),
                RuntimeCompiledModule {
                    source: module.source.clone(),
                    resolved_imports,
                    hash: module.hash.to_string(),
                },
            );
        }
        if !modules.contains_key(&entry) {
            return Err(PluginError::invalid_bundle(format!(
                "client entry {entry:?} is absent from the module graph"
            )));
        }
        Ok(Self {
            plugin_id: plugin.manifest.id.to_string(),
            client: RuntimeModuleGraph { entry, modules },
        })
    }
}

/// Link the synthetic host namespaces before invoking the synchronous
/// CommonJS factory. The existing Boa worker handles the resulting default
/// export, including setup validation, rollback and cleanup.
fn factory_graph(raw: &str) -> RuntimeModuleGraph {
    let mut source = String::new();
    let mut cases = String::new();
    for (index, name) in CLIENT_REQUIRE_HOSTS.iter().enumerate() {
        writeln!(source, "import * as host{index} from \"{name}\";").unwrap();
        writeln!(cases, "case \"{name}\": return host{index};").unwrap();
    }
    writeln!(
        source,
        r#"function runtimeRequire(name) {{
    switch (name) {{
        {cases}
        default: throw new Error('unsupported module "' + name + '" in plugin client code');
    }}
}}
const factory = (
{raw}
);
if (typeof factory !== "function") throw new TypeError("Plugin client bundle is not executable");
const entry = factory(runtimeRequire);
export default entry !== null && typeof entry === "object" ? entry.default : undefined;"#
    )
    .unwrap();
    let module = RuntimeCompiledModule {
        hash: ContentHash::sha256(source.as_bytes()).to_string(),
        source,
        resolved_imports: BTreeMap::new(),
    };
    let entry = "index.client.js".to_owned();
    RuntimeModuleGraph {
        modules: BTreeMap::from([(entry.clone(), module)]),
        entry,
    }
}
