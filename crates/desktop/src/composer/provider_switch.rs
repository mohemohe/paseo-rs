//! A provider chosen for an agent that runs on another one (upstream
//! `composer/provider-switch`). It waits in the composer, with the settings of a draft, until
//! the next message takes the agent there.
use paseo_protocol::{OptionalNullable, QueuedProviderSwitch};

use super::*;

impl State {
    pub(crate) fn supports_provider_switching(&self, server_id: Option<&str>) -> bool {
        let feature = paseo_protocol::PROVIDER_SWITCHING_FEATURE;
        match server_id {
            Some(id) if Some(id) != crate::state::displayed_host(self) => self
                .remote_host_features
                .get(id)
                .is_some_and(|features| features.contains(feature)),
            _ => self.host_supports(feature),
        }
    }
}

/// The agent whose composer `key` is, on this host or in the remote view.
pub(super) fn session<'a>(state: &'a State, key: &ComposerDraftKey) -> Option<&'a AgentSession> {
    if let Some(server_id) = &key.server_id {
        return state
            .remote_agent
            .as_ref()
            .filter(|view| &view.server_id == server_id && view.agent_id == key.agent_id)
            .map(|view| &view.session);
    }
    state
        .workspaces
        .iter()
        .find(|workspace| workspace.id == key.workspace_id)?
        .agents
        .iter()
        .find(|agent| agent.id == key.agent_id)
}

/// The composer a toolbar's controls belong to.
fn owner(state: &State, target: &ControlTarget) -> Option<ComposerDraftKey> {
    match target {
        ControlTarget::Draft(key) | ControlTarget::Switch(key) => Some(key.clone()),
        ControlTarget::Remote {
            server_id,
            agent_id,
            ..
        } => Some(ComposerDraftKey::remote(server_id, agent_id)),
        ControlTarget::Agent { agent_id, .. } => agent_key(state, agent_id),
    }
}

pub(super) fn agent_key(state: &State, agent_id: &str) -> Option<ComposerDraftKey> {
    state
        .workspaces
        .iter()
        .find(|workspace| workspace.agents.iter().any(|agent| agent.id == agent_id))
        .map(|workspace| ComposerDraftKey::new(&workspace.id, agent_id))
}

/// The provider waiting in an agent's composer, while it differs from the one that runs.
pub(crate) fn staged<'a>(state: &'a State, key: &ComposerDraftKey) -> Option<&'a DraftConfig> {
    if key.is_draft() {
        return None;
    }
    let draft = state.compose.drafts.get(key)?;
    let live = &session(state, key)?.config.provider;
    (draft.provider.as_ref() != Some(live)
        && state.supports_provider_switching(key.server_id.as_deref()))
    .then_some(draft)
}

/// Whether a message is taking the agent to its staged provider right now. The choice can no
/// longer change: the host already has it.
pub(crate) fn in_flight(state: &State, key: &ComposerDraftKey) -> bool {
    if let Some(server_id) = &key.server_id {
        return state.remote_switch_in_flight(server_id, &key.agent_id);
    }
    state
        .compose
        .pending_sends
        .values()
        .any(|pending| pending.key == *key && pending.switch.is_some() && !pending.accepted)
}

/// Whether `target`'s controls show choices that were already sent.
pub(crate) fn locked(state: &State, target: &ControlTarget) -> bool {
    match target {
        ControlTarget::Draft(key) => state.compose.creating.contains_key(key),
        ControlTarget::Switch(key) => in_flight(state, key),
        ControlTarget::Agent { .. } | ControlTarget::Remote { .. } => false,
    }
}

pub(crate) fn can_choose_provider(state: &State, target: &ControlTarget) -> bool {
    owner(state, target).is_some_and(|key| {
        state.supports_provider_switching(key.server_id.as_deref()) && !in_flight(state, &key)
    })
}

/// Picks `model` of `provider` for a running agent: a setting of the agent when it already
/// runs there, else the provider its next message moves it to.
pub(crate) fn select_model(state: &mut State, target: &ControlTarget, provider: &str, model: &str) {
    crate::state::set_open_menu(state, None);
    let Some(key) = owner(state, target) else {
        return;
    };
    let Some(live) = session(state, &key).map(|agent| agent.config.provider.clone()) else {
        return;
    };
    if in_flight(state, &key) {
        return;
    }
    if provider == live {
        clear(state, &key);
        let Some(view) = controls_view_for_owner(state, &key) else {
            return;
        };
        // Leaving a staged provider for the model that already runs changes nothing.
        if !matches!(target, ControlTarget::Switch(_)) || view.model_id.as_deref() != Some(model) {
            apply_change_target(
                state,
                &view.target,
                ConfigChange::Model(Some(model.to_owned())),
            );
        }
        return;
    }
    if !state.supports_provider_switching(key.server_id.as_deref()) {
        return;
    }
    stage(
        state,
        key,
        DraftConfig {
            provider: Some(provider.to_owned()),
            model: Some(model.to_owned()),
            ..DraftConfig::default()
        },
    );
}

fn stage(state: &mut State, key: ComposerDraftKey, mut draft: DraftConfig) {
    draft.defaults = state.prefs.create_agent_preferences().clone();
    state.compose.drafts.insert(key, draft);
    ensure_draft_controls(state);
}

/// Puts the switch a queued message carried back into its composer.
pub(super) fn restage(state: &mut State, key: &ComposerDraftKey, switch: QueuedProviderSwitch) {
    if !state.supports_provider_switching(key.server_id.as_deref()) || in_flight(state, key) {
        return;
    }
    stage(
        state,
        key.clone(),
        DraftConfig {
            provider: Some(switch.provider),
            model: switch.model.into_option(),
            thinking_option_id: switch.thinking_option_id.into_option(),
            mode_id: switch.mode_id.into_option(),
            profile_options: switch
                .provider_options
                .unwrap_or_default()
                .into_iter()
                .collect(),
            ..DraftConfig::default()
        },
    );
}

pub(crate) fn clear(state: &mut State, key: &ComposerDraftKey) {
    if !key.is_draft() {
        state.compose.drafts.remove(key);
    }
}

/// Forgets a staged provider the agent already runs on, so it cannot return after a later
/// switch made elsewhere.
pub(super) fn settle(state: &mut State, key: &ComposerDraftKey) {
    let arrived = !key.is_draft()
        && state.compose.drafts.get(key).is_some_and(|draft| {
            session(state, key).is_some_and(|agent| {
                draft.provider.as_deref() == Some(agent.config.provider.as_str())
            })
        });
    if arrived && !in_flight(state, key) {
        clear(state, key);
    }
}

/// What the next message of `key`'s composer carries to change the provider. A message sent
/// while another is already taking the agent there just queues behind it.
pub(crate) fn outgoing(state: &State, key: &ComposerDraftKey) -> Option<QueuedProviderSwitch> {
    let draft = staged(state, key).filter(|_| !in_flight(state, key))?;
    let view = controls_view_for_owner(state, key)?;
    let nullable = |value: Option<String>| match value {
        Some(value) => OptionalNullable::Value(value),
        None => OptionalNullable::Null,
    };
    Some(QueuedProviderSwitch {
        provider: view.provider,
        model: nullable(view.model_id),
        mode_id: nullable(view.mode_id),
        thinking_option_id: nullable(view.thinking_id),
        provider_options: Some(draft.creation_options(&view.toggles)),
    })
}

/// Where the next message takes the agent, for the line above the composer.
pub(crate) fn banner(state: &State, key: &ComposerDraftKey) -> Option<String> {
    let draft = staged(state, key)?;
    if in_flight(state, key) {
        return None;
    }
    let provider = draft.provider.as_deref()?;
    let label = state.compose.catalogue(provider).map_or_else(
        || crate::bridge::provider_label(provider),
        |catalog| provider_label(Some(catalog)),
    );
    let template = if session(state, key)?.status.can_interrupt() {
        "このターン終了後に {0} に切り替えます"
    } else {
        "次のメッセージで {0} に切り替えます"
    };
    Some(trf(state.settings.lang(), template, &[&label]))
}

/// A running agent whose next message takes it to Codex.
pub(crate) fn scene(state: &mut State) {
    state
        .server_info
        .get_or_insert_default()
        .features
        .insert(paseo_protocol::PROVIDER_SWITCHING_FEATURE.into());
    let mut codex = ProviderCatalog::mock_claude();
    codex.provider = "codex".into();
    codex.label = Some("Codex".into());
    codex.models.truncate(1);
    codex.models[0].id = "gpt-6".into();
    codex.models[0].label = "GPT-6".into();
    state.compose.catalogs.push(codex);
    if let Some(view) = controls_view(state) {
        select_model(state, &view.target, "codex", "gpt-6");
    }
}
