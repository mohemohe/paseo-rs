use paseo_plugin_compiler::{CompiledPlugin, ModuleSpecifier};
use paseo_plugin_runtime::{
    PluginError, RuntimeCompiledModule, RuntimeModuleGraph, RuntimeModuleSpecifier,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Serializable mirror of the compiler's client module graph. This is the
/// owned representation that crosses into the dedicated Boa thread.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientPluginBundle {
    pub plugin_id: String,
    pub client: RuntimeModuleGraph,
}

impl ClientPluginBundle {
    pub fn from_compiled(plugin: &CompiledPlugin) -> Result<Self, PluginError> {
        let client = plugin.client.as_ref().ok_or_else(|| {
            PluginError::invalid_bundle("compiled plugin does not contain a client module graph")
        })?;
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
