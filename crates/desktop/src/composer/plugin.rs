//! What plugins read of a composer's agent, and how they change it (upstream
//! `composer/agent-composer` and `composer/draft/composer-agent.ts`).
use paseo_plugin_ui::HostCompletion;

use super::*;

/// Hears whether the change was made.
pub(crate) type ChangeReply = HostCompletion<Result<(), HostCallError>>;

pub(crate) const NOT_CONNECTED: &str = "The host is not connected.";
pub(crate) const AGENT_GONE: &str = "The agent is gone or archived.";
const NO_METADATA: &str = "Update the host to use metadata.";

/// The agent `key`'s composer configures: a running one, or the one a draft creates.
pub(crate) struct Settings {
    pub provider: String,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub thinking: Option<String>,
    /// Defaults included.
    pub options: ProviderOptions,
    pub metadata: EntityMetadata,
}

pub(crate) fn settings(state: &State, key: &ComposerDraftKey) -> Option<Settings> {
    if key.is_draft() {
        let view = controls_view_for_owner(state, key)?;
        let draft = state.compose.drafts.get(key);
        let mut options = ProviderOptions::new();
        if let Some(draft) = draft {
            let own = draft.draft_creation_options(&view.toggles);
            if let Some((resolved, asked)) = &draft.resolved_options
                && draft.controls_loaded.as_ref() == Some(&view.model_id)
            {
                options.clone_from(resolved);
                // Shows an edit before the host has answered.
                if *asked != own {
                    patch_map(&mut options, &draft.plugin_options);
                }
            }
            options.extend(own);
        }
        for toggle in view.toggles {
            options
                .entry(toggle.key)
                .or_insert_with(|| toggle.value.into());
        }
        return Some(Settings {
            provider: view.provider,
            model: view.model_id,
            mode: view.mode_id,
            thinking: view.thinking_id,
            options,
            metadata: draft
                .map(|draft| draft.metadata.clone())
                .unwrap_or_default(),
        });
    }
    // A provider that waits for the next message is not the agent's yet.
    let agent = provider_switch::session(state, key)?;
    let config = &agent.config;
    let overlay = state.compose.overlays.get(&agent.id);
    let catalog = state.compose.catalogue(&config.provider);
    let selection = live_selection(config, catalog, overlay);
    let mut options = config.options.clone();
    for (_, bundle) in overlay.iter().flat_map(|overlay| &overlay.applied) {
        patch_map(&mut options, bundle.options.iter().flatten());
    }
    for (key, (_, value)) in overlay.iter().flat_map(|overlay| &overlay.toggles) {
        options.insert(key.clone(), (*value).into());
    }
    Some(Settings {
        provider: config.provider.clone(),
        model: selection.model_id,
        mode: overlay
            .and_then(|overlay| overlay.mode.as_ref())
            .map(|(_, mode)| mode.clone())
            .or_else(|| config.mode_id.clone()),
        thinking: selection.thinking_id,
        options,
        metadata: config.metadata.clone(),
    })
}

fn draft_mut<'a>(state: &'a mut State, key: &ComposerDraftKey) -> &'a mut DraftConfig {
    let defaults = state.prefs.create_agent_preferences();
    let draft = state.compose.drafts.entry(key.clone());
    draft.or_insert_with(|| DraftConfig {
        defaults: defaults.clone(),
        ..DraftConfig::default()
    })
}

/// Changes a draft at once, and a running agent through its host.
pub(crate) fn change(
    state: &mut State,
    key: &ComposerDraftKey,
    change: ConfigChange,
    reply: ChangeReply,
) {
    if key.is_draft() {
        if let Some(view) = controls_view_for_owner(state, key) {
            apply_view_change(state, view, change);
        }
        return reply.complete(Ok(()));
    }
    let Some(agent) = provider_switch::session(state, key) else {
        return reply.complete(Err(HostCallError::new(AGENT_GONE)));
    };
    if state.live_mode && !state.is_connected() {
        return reply.complete(Err(HostCallError::new(NOT_CONNECTED)));
    }
    let provider = agent.config.provider.clone();
    // The next control change, which may be answered before the call returns.
    let seq = state.compose.next_seq;
    state.compose.plugin_changes.insert(seq, reply);
    change_agent_config(state, &key.agent_id, &provider, change);
    if state.compose.next_seq == seq
        && let Some(reply) = state.compose.plugin_changes.remove(&seq)
    {
        reply.complete(Ok(()));
    }
}

/// Moves a draft to another provider and its default model.
pub(crate) fn set_provider(
    state: &mut State,
    key: &ComposerDraftKey,
    provider: &str,
) -> Result<(), String> {
    if !key.is_draft() {
        return Err("A running agent cannot change provider.".into());
    }
    let catalog = state.compose.catalogue(provider);
    if catalog.is_none_or(|catalog| catalog.error.is_some()) {
        return Err(format!("Unknown or unavailable provider: {provider}"));
    }
    // The default one, not the one used last.
    let (_, model) = resolve_model(catalog, &[]);
    let defaults = state.prefs.create_agent_preferences().clone();
    let draft = draft_mut(state, key);
    if draft.is_fork() {
        return Err("A forked agent keeps its provider.".into());
    }
    draft.reset_provider(provider, &defaults);
    draft.model = model;
    ensure_draft_controls(state);
    Ok(())
}

/// Sets the options of `patch`; a `null` goes back to the default.
pub(crate) fn set_options(
    state: &mut State,
    key: &ComposerDraftKey,
    patch: ProviderOptions,
    reply: ChangeReply,
) {
    if patch.is_empty() {
        return reply.complete(Ok(()));
    }
    if !key.is_draft() {
        let config = AgentConfigApply {
            options: Some(patch),
            ..AgentConfigApply::default()
        };
        return change(state, key, ConfigChange::Apply(Box::new(config)), reply);
    }
    let draft = draft_mut(state, key);
    for (name, value) in patch {
        draft.options.remove(&name);
        draft.plugin_options.insert(name, value);
    }
    ensure_draft_controls(state);
    reply.complete(Ok(()));
}

pub(crate) fn set_metadata(
    state: &mut State,
    key: &ComposerDraftKey,
    patch: EntityMetadata,
    reply: ChangeReply,
) {
    if key.is_draft() {
        patch_map(&mut draft_mut(state, key).metadata, &patch);
        return reply.complete(Ok(()));
    }
    if let Err(error) = supports_metadata(state) {
        return reply.complete(Err(HostCallError::new(error)));
    }
    change(state, key, ConfigChange::Metadata(patch), reply);
}

pub(crate) fn supports_metadata(state: &State) -> Result<(), String> {
    if state.live_mode && !state.host_supports("entityMetadata") {
        return Err(NO_METADATA.into());
    }
    Ok(())
}
