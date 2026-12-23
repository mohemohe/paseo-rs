//! The mode and options of an agent that no user sets up: another agent or a schedule does
//! (upstream `create-agent-mode.ts` and the `resolveCreateConfig` of the providers).
use super::*;
use paseo_agent::providers::{AUTO_ACCEPT, ResolvedProviderConfig, auto_accept, read_legacy_mode};
use paseo_protocol::{AgentMode, AgentSessionConfig, ProviderOptions};

struct Parent {
    provider: String,
    mode: Option<String>,
    /// It works without asking.
    unattended: bool,
}

/// The providers that approve on their own by an option, whatever the mode is.
fn takes_auto_accept(kind: ProviderKind) -> bool {
    matches!(
        kind,
        ProviderKind::OpenCode
            | ProviderKind::Copilot
            | ProviderKind::Antigravity
            | ProviderKind::GenericAcp
    )
}

fn unattended_mode(modes: &[AgentMode]) -> Option<&AgentMode> {
    modes.iter().find(|mode| mode.is_unattended == Some(true))
}

/// Whether the options alone make an agent work without asking.
fn unattended_options(kind: ProviderKind, options: &ProviderOptions) -> bool {
    match kind {
        ProviderKind::Codex => {
            let is =
                |key: &str, value: &str| options.get(key).and_then(Value::as_str) == Some(value);
            is("approval_policy", "never") || is("sandbox_mode", "danger-full-access")
        }
        kind => takes_auto_accept(kind) && auto_accept(options),
    }
}

/// How much a mode allows. `None` when nothing tells.
fn rank(mode: &AgentMode) -> Option<usize> {
    let tiers = ["planning", "safe", "moderate", "dangerous"];
    let tier = mode.color_tier.as_deref()?;
    tiers.iter().position(|known| *known == tier)
}

/// What an agent may do now.
struct Standing {
    provider: Option<ResolvedProviderConfig>,
    mode: Option<String>,
    modes: Vec<AgentMode>,
    options: ProviderOptions,
}

impl Standing {
    fn known(&self, id: &str) -> Option<&AgentMode> {
        self.modes.iter().find(|mode| mode.id == id)
    }

    fn unattended(&self, mode: Option<&str>, options: &ProviderOptions) -> bool {
        let mode = mode.and_then(|mode| self.known(mode));
        mode.is_some_and(|mode| mode.is_unattended == Some(true))
            || self
                .provider
                .as_ref()
                .is_some_and(|provider| unattended_options(provider.kind, options))
    }
}

/// Writes down what [`read_legacy_mode`] made of the mode that an OpenCode agent was saved with.
pub(super) fn upgrade_legacy_record(record: &mut StoredAgentRecord) {
    let config = record.config.as_option();
    let configured = config.and_then(|config| config.mode_id.as_option());
    let mut mode = record.last_mode_id.as_option().or(configured).cloned();
    let mut options = ProviderOptions::new();
    if !read_legacy_mode(&mut mode, &mut options) {
        return;
    }
    record.last_mode_id = optional_string_to_stored(mode.clone());
    let mut config = record.config.as_option().cloned().unwrap_or_default();
    config.mode_id = optional_string_to_stored(mode);
    let mut stored = config
        .provider_options
        .as_option()
        .cloned()
        .unwrap_or_default();
    stored.extend(options);
    config.provider_options = StoredOptionalNullable::Value(stored);
    record.config = StoredOptionalNullable::Value(config);
}

impl AgentService {
    /// Fills in what the request leaves out. `parent` is the agent that asks for the new one,
    /// and nobody answers an `unattended` one.
    pub(super) async fn complete_config(
        &self,
        config: &mut AgentSessionConfig,
        parent: Option<&StoredAgentRecord>,
        unattended: bool,
    ) -> Result<(), String> {
        self.read_legacy_config(config).await?;
        // The creation itself reports a provider that does not exist.
        let Some(target) = resolve_provider(&self.inner, &config.provider).await? else {
            return Ok(());
        };
        let parent = match parent {
            Some(record) => {
                let standing = self.standing(record).await?;
                Some(Parent {
                    provider: record.provider.clone(),
                    unattended: standing.unattended(standing.mode.as_deref(), &standing.options),
                    mode: standing.mode,
                })
            }
            None => None,
        };
        let unattended = unattended || parent.as_ref().is_some_and(|parent| parent.unattended);
        if unattended && takes_auto_accept(target.kind) {
            let given = config.feature_values.as_ref();
            if given.is_none_or(|given| !given.contains_key(AUTO_ACCEPT)) {
                let options = config.provider_options.get_or_insert_default();
                options
                    .entry(AUTO_ACCEPT.to_owned())
                    .or_insert(Value::Bool(true));
            }
        }
        if let Some(mode) = &config.mode_id {
            // A project can switch off the agents that OpenCode comes with.
            let fixed = target.kind != ProviderKind::OpenCode;
            if fixed && target.default_modes.iter().any(|known| &known.id == mode) {
                return Ok(());
            }
            let listed = Box::pin(self.provider_catalog(&config.provider, Some(&config.cwd)));
            let modes = listed.await?.modes.unwrap_or_default();
            if modes.iter().any(|known| &known.id == mode) {
                return Ok(());
            }
            let names: Vec<&str> = modes.iter().map(|mode| mode.id.as_str()).collect();
            let names = if names.is_empty() {
                "(none)".to_owned()
            } else {
                names.join(", ")
            };
            return Err(format!(
                "Invalid mode '{mode}' for provider '{}'. Available modes: {names}",
                config.provider
            ));
        }
        if let Some(parent) = &parent
            && parent.provider == config.provider
        {
            config.mode_id.clone_from(&parent.mode);
            return Ok(());
        }
        // The option does it, and a mode of that name may not exist.
        let by_option = match target.kind {
            ProviderKind::OpenCode => true,
            kind => parent.is_some() && takes_auto_accept(kind),
        };
        if (unattended && by_option) || (parent.is_none() && !unattended) {
            return Ok(());
        }
        let modes = if target.default_modes.is_empty() {
            let listed = Box::pin(self.provider_catalog(&config.provider, Some(&config.cwd)));
            listed.await?.modes.unwrap_or_default()
        } else {
            target.default_modes
        };
        if unattended && let Some(mode) = unattended_mode(&modes) {
            config.mode_id = Some(mode.id.clone());
            return Ok(());
        }
        let Some(parent) = parent.filter(|_| !modes.is_empty()) else {
            return Ok(());
        };
        let modes: Vec<&str> = modes.iter().map(|mode| mode.id.as_str()).collect();
        Err(format!(
            "cannot inherit mode '{mode}' from caller (provider '{from}') for new agent (provider '{to}'). Pass an explicit mode in settings.modeId. Available modes for '{to}': {modes}",
            mode = parent.mode.as_deref().unwrap_or("<none>"),
            from = parent.provider,
            to = config.provider,
            modes = modes.join(", "),
        ))
    }

    /// Reads a mode that older versions offered.
    pub(super) async fn read_legacy_config(
        &self,
        config: &mut AgentSessionConfig,
    ) -> Result<(), String> {
        let provider = resolve_provider(&self.inner, &config.provider).await?;
        if provider.is_some_and(|provider| provider.kind == ProviderKind::OpenCode) {
            let mut accepts = ProviderOptions::new();
            if read_legacy_mode(&mut config.mode_id, &mut accepts) {
                let options = config.provider_options.get_or_insert_default();
                options.extend(accepts);
            }
        }
        Ok(())
    }

    async fn standing(&self, record: &StoredAgentRecord) -> Result<Standing, String> {
        let provider = resolve_provider(&self.inner, &record.provider).await?;
        let snapshot = self.tool_snapshot(record).await;
        let mut modes = snapshot.available_modes;
        let mut options = ProviderOptions::new();
        if let Some(provider) = &provider {
            // The session may know less about a mode than its provider does.
            for known in &provider.default_modes {
                match modes.iter_mut().find(|mode| mode.id == known.id) {
                    Some(mode) => {
                        mode.is_unattended = mode.is_unattended.or(known.is_unattended);
                        if mode.color_tier.is_none() {
                            mode.color_tier.clone_from(&known.color_tier);
                        }
                    }
                    None => modes.push(known.clone()),
                }
            }
            options.extend(provider.options.clone());
        }
        options.extend(config::stored_provider_options(record));
        Ok(Standing {
            provider,
            mode: snapshot.current_mode_id.into_option(),
            modes,
            options,
        })
    }

    /// An agent may not give itself more freedom than its user gave it (upstream
    /// `assertSelfWithinCeiling`).
    pub(crate) async fn check_self_change(
        &self,
        record: &StoredAgentRecord,
        mode: Option<&str>,
        patch: Option<&ProviderOptions>,
    ) -> Result<(), String> {
        let now = self.standing(record).await?;
        if now.unattended(now.mode.as_deref(), &now.options) {
            return Ok(());
        }
        let provider = &record.provider;
        let default = || {
            let id = now.provider.as_ref()?.default_mode_id.as_deref()?;
            let mode = now.known(id)?;
            (mode.is_unattended != Some(true)).then_some(id)
        };
        let current = now.mode.as_deref().or_else(default);
        let label = current.unwrap_or("<default>");
        let mut options = now.options.clone();
        for (key, value) in patch.into_iter().flatten() {
            // `null` brings back what the provider is configured with.
            let configured = || now.provider.as_ref()?.options.get(key).cloned();
            let value = Some(value.clone()).filter(|value| !value.is_null());
            match value.or_else(configured) {
                Some(value) => options.insert(key.clone(), value),
                None => options.remove(key),
            };
        }
        let Some(mode) = mode else {
            if now.unattended(now.mode.as_deref(), &options) {
                return Err(format!(
                    "Agent caller in mode '{label}' ({provider}) cannot enable unattended options on itself"
                ));
            }
            return Ok(());
        };
        if now.unattended(Some(mode), &options) {
            return Err(format!(
                "Agent caller in mode '{label}' ({provider}) cannot set unattended mode or options for '{provider}'"
            ));
        }
        if now.mode.as_deref() == Some(mode) {
            return Ok(());
        }
        let ranked = |mode: Option<&str>| mode.and_then(|mode| now.known(mode)).and_then(rank);
        match (ranked(current), ranked(Some(mode))) {
            (Some(current), Some(target)) if target <= current => Ok(()),
            (Some(_), Some(_)) => Err(format!(
                "Agent caller in mode '{label}' ({provider}) cannot set more permissive mode '{mode}' ({provider})"
            )),
            _ => Err(format!(
                "Agent caller in constrained mode '{label}' ({provider}) cannot switch to unclassified mode '{mode}' ({provider})"
            )),
        }
    }
}
