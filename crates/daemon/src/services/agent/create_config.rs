//! The mode and options of an agent that no user sets up: another agent or a schedule does
//! (upstream `create-agent-mode.ts` and the `resolveCreateConfig` of the providers).
use super::*;
use paseo_agent::providers::{AUTO_ACCEPT, auto_accept};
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

impl AgentService {
    /// Fills in what the request leaves out. `parent` is the agent that asks for the new one,
    /// and nobody answers an `unattended` one.
    pub(super) async fn complete_config(
        &self,
        config: &mut AgentSessionConfig,
        parent: Option<&StoredAgentRecord>,
        unattended: bool,
    ) -> Result<(), String> {
        // The creation itself reports a provider that does not exist.
        let Some(target) = resolve_provider(&self.inner, &config.provider).await? else {
            return Ok(());
        };
        let parent = match parent {
            Some(record) => Some(self.parent(record).await?),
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
        if config.mode_id.is_some() {
            return Ok(());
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
            let listed = self.provider_catalog(&config.provider, Some(&config.cwd));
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

    async fn parent(&self, record: &StoredAgentRecord) -> Result<Parent, String> {
        let provider = resolve_provider(&self.inner, &record.provider).await?;
        let snapshot = self.tool_snapshot(record).await;
        let mode = snapshot.current_mode_id.into_option();
        let named = |modes: &[AgentMode]| {
            let mut modes = modes
                .iter()
                .filter(|known| Some(&known.id) == mode.as_ref());
            modes.any(|mode| mode.is_unattended == Some(true))
        };
        let accepts = provider.as_ref().is_some_and(|provider| {
            let mut options: ProviderOptions = provider.options.clone().into_iter().collect();
            options.extend(config::stored_provider_options(record));
            takes_auto_accept(provider.kind) && auto_accept(&options)
        });
        Ok(Parent {
            provider: record.provider.clone(),
            unattended: accepts
                || named(&snapshot.available_modes)
                || provider.is_some_and(|provider| named(&provider.default_modes)),
            mode,
        })
    }
}
