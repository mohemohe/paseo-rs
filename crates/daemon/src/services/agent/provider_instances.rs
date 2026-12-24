//! Copies of a plugin's provider that each have their own settings, secrets and directory
//! (upstream `agent/provider-instances/`). The plugin decides how a copy launches.
use super::*;
use paseo_core::config::ProviderOverride;
use paseo_plugin_runtime::PluginProviderInstanceMetadata;
use paseo_protocol::ProviderInstanceSettingsSnapshot;
use serde_json::Map;
use std::sync::Mutex as StdMutex;

use crate::services::plugin::PluginService;

const SECRETS_VERSION: u64 = 1;

/// One configured copy of a provider that declares instance hooks.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Instance {
    pub(super) id: String,
    /// The registered provider it is a copy of. A plugin's own provider is one of itself.
    pub(super) base: String,
    pub(super) plugin_id: String,
    pub(super) generation: u64,
    pub(super) hooks: PluginProviderInstanceMetadata,
    pub(super) own_directory: bool,
    pub(super) settings: Map<String, Value>,
    pub(super) env: BTreeMap<String, String>,
}

/// What an instance adds to a launch (upstream `ResolvedProviderInstance`). What the user
/// configured wins over `env`, and `env` over `unset_env`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct InstanceLaunch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) unset_env: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credential_binding_key: Option<String>,
}

/// What the hooks may see.
struct View {
    settings: Value,
    secrets: BTreeMap<String, String>,
}

struct Resolved {
    instance: Instance,
    launch: InstanceLaunch,
}

/// Held by whoever uses what an instance has saved. Has how it launches until that changes.
type Lane = Arc<Mutex<Option<Resolved>>>;

pub(super) struct ProviderInstances {
    storage: Arc<Storage>,
    lanes: StdMutex<HashMap<String, Lane>>,
    /// The providers as last configured, to tell which were deleted.
    configured: StdMutex<BTreeMap<String, ProviderOverride>>,
}

impl ProviderInstances {
    /// Tells whether an ID was last used as an instance of a base. Reads a file.
    pub(super) fn used(&self) -> impl Fn(&str, &str) -> bool + Send + 'static {
        let storage = self.storage.clone();
        move |id, base| {
            storage
                .read()
                .is_ok_and(|file| file.owners.get(id).is_some_and(|owner| owner == base))
        }
    }
}

impl Instance {
    fn has(&self, operation: &str) -> bool {
        self.hooks.operations.iter().any(|known| known == operation)
    }

    fn fields(&self) -> &[Value] {
        self.hooks.fields.as_deref().unwrap_or_default()
    }

    fn secret_keys(&self) -> impl Iterator<Item = &str> {
        self.fields()
            .iter()
            .filter(|field| field["type"] == "secret")
            .filter_map(|field| field["key"].as_str())
    }

    /// Secrets reach the hooks only as such, so one that was saved in the settings is ignored.
    fn saved_settings(&self) -> Map<String, Value> {
        let secrets: HashSet<_> = self.secret_keys().collect();
        let mut settings = self.settings.clone();
        settings.retain(|key, _| !secrets.contains(key.as_str()));
        settings
    }

    /// The visible required secrets that have no value.
    fn missing_secrets(&self, view: &View) -> Vec<&str> {
        let fields = self.fields().iter();
        fields
            .filter(|field| field["type"] == "secret" && field["required"] == true)
            .filter(|field| self.is_visible(field, &view.settings))
            .filter_map(|field| field["key"].as_str())
            .filter(|key| !view.secrets.contains_key(*key))
            .collect()
    }

    fn is_visible(&self, field: &Value, settings: &Value) -> bool {
        let Some(condition) = field.get("visibleWhen").filter(|when| when.is_object()) else {
            return true;
        };
        let key = &condition["key"];
        let default = || {
            let mut fields = self.fields().iter();
            fields
                .find(|field| field["key"] == *key)
                .and_then(|field| field.get("default"))
        };
        let actual = key.as_str().and_then(|key| settings.get(key));
        let actual = actual.or_else(default);
        match condition.get("equals") {
            Some(Value::Array(expected)) => actual.is_some_and(|value| expected.contains(value)),
            expected => expected == actual,
        }
    }

    fn check_launchable(&self, view: &View) -> Result<(), String> {
        let missing = self.missing_secrets(view);
        if missing.is_empty() {
            return Ok(());
        }
        Err(format!(
            "Provider \"{}\" is missing required secrets: {}.",
            self.id,
            missing.join(", ")
        ))
    }

    async fn call(&self, plugin: &PluginService, request: Value) -> Result<Value, String> {
        plugin
            .provider_instance(&self.plugin_id, &self.base, request)
            .await
    }

    /// The settings that the plugin accepts, and the secrets of the fields visible under them.
    async fn view(
        &self,
        plugin: &PluginService,
        stored: BTreeMap<String, String>,
    ) -> Result<View, String> {
        let settings = self.saved_settings();
        if !self.has("context") {
            return Ok(View {
                settings: settings.into(),
                secrets: BTreeMap::new(),
            });
        }
        let input = json!({"settings": settings, "stored": stored});
        let mut answer = self
            .call(plugin, json!({"operation": "context", "input": input}))
            .await?;
        if let Some(reason) = answer["invalid"].as_str() {
            return Err(format!(
                "Provider \"{}\" has invalid settings: {reason}",
                self.id
            ));
        }
        Ok(View {
            settings: answer["settings"].take(),
            secrets: serde_json::from_value(answer["secrets"].take())
                .map_err(|error| error.to_string())?,
        })
    }

    fn context(&self, view: &View, directory: Option<&Path>) -> Value {
        let mut context = json!({
            "id": self.id,
            "baseProvider": self.base,
            "settings": view.settings,
            "secrets": view.secrets,
            "env": self.env,
        });
        if let Some(directory) = directory {
            context["instanceDir"] = json!(directory);
        }
        context
    }

    async fn resolve(
        &self,
        plugin: &PluginService,
        context: &Value,
    ) -> Result<InstanceLaunch, String> {
        if !self.has("resolve") {
            return Ok(InstanceLaunch::default());
        }
        let request = json!({"operation": "resolve", "context": context});
        let answer = self.call(plugin, request).await?;
        serde_json::from_value(answer).map_err(|error| {
            format!(
                "Provider \"{}\" resolved to an invalid launch: {error}",
                self.id
            )
        })
    }
}

impl ProviderInstances {
    pub(super) fn new(home: &Path) -> Self {
        let home = std::path::absolute(home).unwrap_or_else(|_| home.to_owned());
        Self {
            storage: Arc::new(Storage {
                home,
                file: StdMutex::default(),
            }),
            lanes: StdMutex::default(),
            configured: StdMutex::default(),
        }
    }

    fn configured(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, ProviderOverride>> {
        self.configured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lane(&self, id: &str) -> Lane {
        let mut lanes = self.lanes.lock().unwrap_or_else(PoisonError::into_inner);
        lanes.entry(id.to_owned()).or_default().clone()
    }

    /// How the instance launches. Asked once until its configuration or a secret changes. Nothing
    /// may launch it while this fails.
    pub(super) async fn resolve(
        &self,
        plugin: &PluginService,
        instance: &Instance,
    ) -> Result<InstanceLaunch, String> {
        let lane = self.lane(&instance.id);
        let mut known = lane.lock().await;
        if let Some(known) = known.as_ref().filter(|known| known.instance == *instance) {
            return Ok(known.launch.clone());
        }
        let stored = self.storage.claim(instance, self.applied(instance)).await?;
        let view = instance.view(plugin, stored).await?;
        instance.check_launchable(&view)?;
        let directory = if instance.own_directory {
            Some(self.storage.ensure_directory(&instance.id).await?)
        } else {
            None
        };
        let context = instance.context(&view, directory.as_deref());
        let launch = instance.resolve(plugin, &context).await?;
        if instance.has("prepare") {
            let request = json!({"operation": "prepare", "context": context});
            instance.call(plugin, request).await?;
        }
        *known = Some(Resolved {
            instance: instance.clone(),
            launch: launch.clone(),
        });
        Ok(launch)
    }

    /// Whether the configuration in use has the instance with this base. The file may have an
    /// edit that is not reloaded yet, or was refused.
    fn applied(&self, instance: &Instance) -> bool {
        let configured = self.configured();
        let own = configured.get(&instance.id);
        let base = own.and_then(|own| own.extends.as_ref());
        base.unwrap_or(&instance.id) == &instance.base
    }

    /// What a client needs to edit the instance, without a secret value.
    pub(super) async fn describe(
        &self,
        instance: &Instance,
    ) -> Result<Option<ProviderInstanceSettingsSnapshot>, String> {
        let Some(fields) = &instance.hooks.fields else {
            return Ok(None);
        };
        let mut values = instance.saved_settings();
        values.retain(|key, _| fields.iter().any(|field| field["key"] == key.as_str()));
        Ok(Some(ProviderInstanceSettingsSnapshot {
            fields: fields.clone(),
            values,
            secret_status: self.storage.status(instance).await?,
        }))
    }

    /// Stores or clears secrets. Returns which of them have a value now.
    pub(super) async fn set_secrets(
        &self,
        instance: &Instance,
        updates: BTreeMap<String, Option<String>>,
    ) -> Result<BTreeMap<String, bool>, String> {
        let known: HashSet<_> = instance.secret_keys().collect();
        let unknown: Vec<_> = updates
            .keys()
            .map(String::as_str)
            .filter(|key| !known.contains(key))
            .collect();
        if !unknown.is_empty() {
            return Err(format!(
                "Provider \"{}\" has no secret fields named: {}.",
                instance.id,
                unknown.join(", ")
            ));
        }
        let lane = self.lane(&instance.id);
        let mut resolved = lane.lock().await;
        let applied = self.applied(instance);
        self.storage.claim(instance, applied).await?;
        self.storage.set(&instance.id, updates).await?;
        *resolved = None;
        self.storage.status(instance).await
    }

    /// Lets the provider clean up after a deleted instance, then deletes what it had saved. That
    /// happens even when the provider fails or is gone.
    async fn remove(&self, id: &str, instance: Option<(&PluginService, &Instance)>) {
        let lane = self.lane(id);
        let mut known = lane.lock().await;
        let known = known.take();
        if let Some((plugin, instance)) = instance
            && let Err(error) = self.clean_up(plugin, instance, known).await
        {
            tracing::warn!(provider = id, %error, "a provider did not clean up a deleted instance");
        }
        if let Err(error) = self.storage.remove(id).await {
            tracing::warn!(provider = id, %error, "failed to delete a provider instance");
        }
    }

    async fn clean_up(
        &self,
        plugin: &PluginService,
        instance: &Instance,
        known: Option<Resolved>,
    ) -> Result<(), String> {
        if !instance.has("cleanup") {
            return Ok(());
        }
        // Another provider's state is not for this one to see.
        let Some(stored) = self.storage.owned(instance).await? else {
            return Ok(());
        };
        let view = instance.view(plugin, stored).await?;
        let directory = instance
            .own_directory
            .then(|| self.storage.directory(&instance.id))
            .transpose()?;
        let context = instance.context(&view, directory.as_deref());
        // An instance that cannot launch anymore still gets its cleanup.
        let resolved = match known.filter(|known| known.instance == *instance) {
            Some(known) => known.launch,
            None if instance.check_launchable(&view).is_ok() => {
                let resolved = instance.resolve(plugin, &context).await;
                resolved.unwrap_or_default()
            }
            None => InstanceLaunch::default(),
        };
        let request = json!({"operation": "cleanup", "context": context, "resolved": resolved});
        instance.call(plugin, request).await.map(drop)
    }
}

impl AgentService {
    /// Notes the providers of the daemon's start, to tell later which were deleted.
    pub(super) fn watch_instances(&self) {
        if let Ok(overrides) = read_provider_overrides(&self.inner.paseo_home) {
            *self.inner.instances.configured() = overrides;
        }
    }

    /// Deletes what the instances had saved that a change of the configuration removed. `removed`
    /// are those that a client asked to delete, which can be a plugin's own provider.
    pub(crate) async fn providers_configured(&self, removed: Vec<String>) {
        let home = self.inner.paseo_home.clone();
        let read = tokio::task::spawn_blocking(move || read_provider_overrides(&home));
        let Ok(Ok(now)) = read.await else { return };
        let before = std::mem::replace(&mut *self.inner.instances.configured(), now.clone());
        let extends = |known: Option<&ProviderOverride>| known.and_then(|own| own.extends.clone());
        let mut deleted: BTreeSet<String> = removed
            .into_iter()
            .filter(|id| !now.contains_key(id))
            .collect();
        // Another base makes the ID a new instance of another provider.
        deleted.extend(
            before
                .iter()
                .filter(|(id, own)| own.extends != extends(now.get(*id)))
                .map(|(id, _)| id.clone()),
        );
        if deleted.is_empty() {
            return;
        }
        let registered = plugin_provider_metadata(&self.inner);
        for id in deleted {
            let own = before.get(&id);
            let base = extends(own).unwrap_or_else(|| id.clone());
            let instance = registered
                .iter()
                .find(|(_, _, metadata)| metadata.id == base)
                .and_then(|(plugin, generation, metadata)| {
                    instance_of(&id, plugin, *generation, metadata, own)
                });
            let service = self.clone();
            let remains = now.contains_key(&id);
            tokio::spawn(async move {
                let plugin = service.inner.plugin.get();
                let plugin = plugin.and_then(Weak::upgrade);
                let instance = plugin.as_deref().zip(instance.as_ref());
                service.inner.instances.remove(&id, instance).await;
                if remains {
                    service.refresh_accounts(vec![id]);
                }
            });
        }
    }

    /// The accounts of the plugin providers that are instances or have their own environment or
    /// command.
    pub(super) async fn plugin_usage_environments(
        &self,
        overrides: &BTreeMap<String, ProviderOverride>,
        providers: Vec<PluginProvider>,
    ) -> Vec<ProviderUsageEnvironment> {
        let mut environments = Vec::new();
        for provider in providers {
            let config = &provider.config;
            let own_launch = provider.instance.is_some()
                || !config.env.is_empty()
                || configures_command(overrides, config);
            if config.enabled && own_launch {
                environments.extend(self.plugin_usage_environment(&provider).await);
            }
        }
        environments
    }

    /// `None` for an instance that cannot launch, since its account would be looked for in the
    /// daemon's own environment.
    pub(super) async fn plugin_usage_environment(
        &self,
        provider: &PluginProvider,
    ) -> Option<ProviderUsageEnvironment> {
        let plugin = self.inner.plugin.get().and_then(Weak::upgrade)?;
        let config = &provider.config;
        let launch = provider.resolve_instance(&self.inner, &plugin).await.ok()?;
        // Without its command, a login can still be found by the environment.
        let resolved = match plugin_provider_launch(config, &launch) {
            Ok(resolved) => resolved,
            Err(_) if provider.instance.is_some() => return None,
            Err(_) => None,
        };
        let mut env = launch.env.unwrap_or_default();
        env.extend(config.env.clone());
        let unset = launch.unset_env.unwrap_or_default();
        let (command, args) = resolved.map_or_else(Default::default, |launch| {
            let command = launch["command"].as_str().unwrap_or_default().to_owned();
            let args = serde_json::from_value(launch["args"].clone());
            (command, args.unwrap_or_default())
        });
        Some(ProviderUsageEnvironment {
            configured_env_keys: env.keys().cloned().collect(),
            provider: provider.metadata.id.clone(),
            env: paseo_agent::login_shell::launch_env_without(&unset, env),
            launch: UsageLaunch { command, args },
            label: config.label.clone(),
        })
    }

    /// Upstream `setInstanceSecrets`.
    pub(crate) async fn set_instance_secrets(
        &self,
        provider: &str,
        secrets: BTreeMap<String, Option<String>>,
    ) -> Result<BTreeMap<String, bool>, String> {
        let providers = plugin_providers(&self.inner).await?;
        let instance = providers
            .into_iter()
            .find(|known| known.config.id == provider)
            .and_then(|known| known.instance)
            .ok_or_else(|| {
                format!("Provider \"{provider}\" has no configurable instance settings")
            })?;
        let status = self.inner.instances.set_secrets(&instance, secrets).await?;
        self.refresh_accounts(vec![provider.to_owned()]);
        Ok(status)
    }
}

/// `None` when the provider has no instance hooks.
pub(super) fn instance_of(
    id: &str,
    plugin_id: &str,
    generation: u64,
    metadata: &paseo_plugin_runtime::PluginProviderMetadata,
    configured: Option<&ProviderOverride>,
) -> Option<Instance> {
    let hooks = metadata.instance.clone()?;
    let settings = configured.and_then(|own| own.instance_settings.clone());
    Some(Instance {
        id: id.to_owned(),
        base: metadata.id.clone(),
        plugin_id: plugin_id.to_owned(),
        generation,
        hooks,
        own_directory: configured.is_some_and(|own| own.instance_dir == Some(true)),
        settings: settings.unwrap_or_default(),
        env: configured
            .and_then(|own| own.env.clone())
            .unwrap_or_default(),
    })
}

/// `providers/<id>/` and `provider-secrets.json` in the daemon's home.
struct Storage {
    home: PathBuf,
    /// Changes read the whole file and write it back.
    file: StdMutex<()>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct SecretsFile {
    version: u64,
    instances: BTreeMap<String, BTreeMap<String, String>>,
    /// The provider that each ID was last used with. No other gets to see its secrets.
    #[serde(default)]
    owners: BTreeMap<String, String>,
    /// IDs whose directory could not be deleted. Whoever uses one next deletes it first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_deletion: Vec<String>,
}

impl SecretsFile {
    fn forget(&mut self, id: &str) {
        self.instances.remove(id);
        self.owners.remove(id);
        self.pending_deletion.retain(|pending| pending != id);
    }

    /// The secrets of the instance, unless its ID was last used with another provider.
    fn owned(&self, instance: &Instance) -> Option<BTreeMap<String, String>> {
        (self.owners.get(&instance.id) == Some(&instance.base)).then(|| {
            let secrets = self.instances.get(&instance.id);
            secrets.cloned().unwrap_or_default()
        })
    }
}

impl Storage {
    fn path(&self) -> PathBuf {
        self.home.join("provider-secrets.json")
    }

    /// Such an ID has no separators or dots, so it stays inside `providers/`.
    fn directory(&self, id: &str) -> Result<PathBuf, String> {
        let valid = id.starts_with(|first: char| first.is_ascii_lowercase())
            && id
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        if !valid {
            return Err(format!(
                "Provider ID \"{id}\" must match ^[a-z][a-z0-9-]*$."
            ));
        }
        Ok(self.home.join("providers").join(id))
    }

    fn read(&self) -> Result<SecretsFile, String> {
        let path = self.path();
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SecretsFile {
                    version: SECRETS_VERSION,
                    instances: BTreeMap::new(),
                    owners: BTreeMap::new(),
                    pending_deletion: Vec::new(),
                });
            }
            Err(error) => return Err(format!("Cannot read {}: {error}", path.display())),
        };
        // Writing over a file that cannot be read would destroy the user's secrets. What is wrong
        // with it can show a part of one.
        serde_json::from_slice::<SecretsFile>(&raw)
            .ok()
            .filter(|file| file.version == SECRETS_VERSION)
            .ok_or_else(|| {
                format!(
                    "Cannot read {} (provider-secrets): the file is not valid.",
                    path.display()
                )
            })
    }

    async fn with<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self, &mut SecretsFile) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let storage = self.clone();
        tokio::task::spawn_blocking(move || {
            let _file = storage.file.lock().unwrap_or_else(PoisonError::into_inner);
            let mut file = storage.read()?;
            let before = file.clone();
            let result = work(&storage, &mut file);
            // What was noted before a failure has to be known later.
            if file != before {
                let mut text =
                    serde_json::to_string_pretty(&file).map_err(|error| error.to_string())?;
                text.push('\n');
                paseo_core::private_files::write_private_file_atomic(&storage.path(), text)
                    .map_err(|error| {
                        format!("Cannot write {}: {error}", storage.path().display())
                    })?;
            }
            result
        })
        .await
        .map_err(|error| error.to_string())?
    }

    /// Makes what is saved under the ID the instance's own, and returns its secrets.
    async fn claim(
        self: &Arc<Self>,
        instance: &Instance,
        applied: bool,
    ) -> Result<BTreeMap<String, String>, String> {
        let instance = instance.clone();
        self.with(move |storage, file| {
            let (id, base) = (&instance.id, &instance.base);
            // It can be deleted while a launch still waits here.
            if id != base {
                let configured = read_provider_overrides(&storage.home)?;
                let extends = configured.get(id).and_then(|own| own.extends.as_ref());
                if extends != Some(base) {
                    return Err(format!("Provider \"{id}\" was removed."));
                }
            }
            let pending = file.pending_deletion.contains(id);
            let replaces = file.owners.get(id).is_some_and(|owner| owner != base);
            if replaces && !applied {
                return Err(format!(
                    "Provider \"{id}\" has another base in a configuration that is not in use yet."
                ));
            }
            if pending || replaces {
                storage.delete_directory(id)?;
                file.forget(id);
            }
            file.owners.insert(id.clone(), base.clone());
            Ok(file.instances.get(id).cloned().unwrap_or_default())
        })
        .await
    }

    async fn owned(
        self: &Arc<Self>,
        instance: &Instance,
    ) -> Result<Option<BTreeMap<String, String>>, String> {
        let instance = instance.clone();
        self.with(move |_, file| Ok(file.owned(&instance))).await
    }

    async fn status(
        self: &Arc<Self>,
        instance: &Instance,
    ) -> Result<BTreeMap<String, bool>, String> {
        let stored = self.owned(instance).await?.unwrap_or_default();
        Ok(instance
            .secret_keys()
            .map(|key| {
                let set = stored.get(key).is_some_and(|value| !value.is_empty());
                (key.to_owned(), set)
            })
            .collect())
    }

    async fn set(
        self: &Arc<Self>,
        id: &str,
        updates: BTreeMap<String, Option<String>>,
    ) -> Result<(), String> {
        let id = id.to_owned();
        self.with(move |_, file| {
            let secrets = file.instances.entry(id.clone()).or_default();
            for (key, value) in updates {
                match value {
                    Some(value) => secrets.insert(key, value),
                    None => secrets.remove(&key),
                };
            }
            if secrets.is_empty() {
                file.instances.remove(&id);
            }
            Ok(())
        })
        .await
    }

    async fn ensure_directory(self: &Arc<Self>, id: &str) -> Result<PathBuf, String> {
        let directory = self.directory(id)?;
        tokio::task::spawn_blocking(move || {
            use paseo_core::private_files::ensure_private_directory;

            let parent = directory.parent().unwrap_or(&directory);
            ensure_private_directory(parent)
                .and_then(|()| ensure_private_directory(&directory))
                .map_err(|error| format!("Cannot create {}: {error}", directory.display()))?;
            Ok(directory)
        })
        .await
        .map_err(|error| error.to_string())?
    }

    fn delete_directory(&self, id: &str) -> Result<(), String> {
        let directory = self.directory(id)?;
        match std::fs::remove_dir_all(&directory) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("Cannot delete {}: {error}", directory.display()))
            }
            _ => Ok(()),
        }
    }

    /// The secrets go even when the directory stays.
    async fn remove(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let id = id.to_owned();
        self.directory(&id)?;
        self.with(move |storage, file| {
            let deleted = storage.delete_directory(&id);
            file.forget(&id);
            if deleted.is_err() {
                file.pending_deletion.push(id);
            }
            deleted
        })
        .await
    }
}
