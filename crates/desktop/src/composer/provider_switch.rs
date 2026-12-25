//! A provider chosen for an agent that runs on another one (upstream
//! `composer/provider-switch`). It waits in the composer, with the settings of a draft, until
//! the next message takes the agent there.
use paseo_protocol::QueuedProviderSwitch;

use super::*;
use crate::timeline::{ProviderMove, TimelineEntry, TimelineMarker};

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

fn session_mut<'a>(state: &'a mut State, key: &ComposerDraftKey) -> Option<&'a mut AgentSession> {
    if let Some(server_id) = &key.server_id {
        return state
            .remote_agent
            .as_mut()
            .filter(|view| &view.server_id == server_id && view.agent_id == key.agent_id)
            .map(|view| &mut view.session);
    }
    state.agent_by_id_mut(&key.agent_id)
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

pub(crate) fn agent_key(state: &State, agent_id: &str) -> Option<ComposerDraftKey> {
    state
        .workspaces
        .iter()
        .find(|workspace| workspace.agents.iter().any(|agent| agent.id == agent_id))
        .map(|workspace| ComposerDraftKey::new(&workspace.id, agent_id))
}

/// The provider waiting in an agent's composer, while it differs from the one that runs. During
/// a switch even the one that still runs waits: the agent is about to leave it.
pub(crate) fn staged<'a>(state: &'a State, key: &ComposerDraftKey) -> Option<&'a DraftConfig> {
    if key.is_draft() {
        return None;
    }
    let key = &key.of_agent();
    let draft = state.compose.drafts.get(key)?;
    let live = &session(state, key)?.config.provider;
    ((draft.provider.as_ref() != Some(live) || in_flight(state, key))
        && state.supports_provider_switching(key.server_id.as_deref()))
    .then_some(draft)
}

/// Whether a message is taking the agent to its staged provider right now. A change made
/// meanwhile reaches the agent once it has moved (see [`delivered`]).
pub(crate) fn in_flight(state: &State, key: &ComposerDraftKey) -> bool {
    if let Some(server_id) = &key.server_id {
        return state.remote_switch_in_flight(server_id, &key.agent_id);
    }
    state.compose.pending_sends.values().any(|pending| {
        pending.key.of_agent() == key.of_agent() && pending.switch.is_some() && !pending.accepted
    })
}

/// Whether `target`'s controls show choices that were already sent.
pub(crate) fn locked(state: &State, target: &ControlTarget) -> bool {
    matches!(target, ControlTarget::Draft(key) if state.compose.creating.contains_key(key))
}

pub(crate) fn can_choose_provider(state: &State, target: &ControlTarget) -> bool {
    owner(state, target)
        .is_some_and(|key| state.supports_provider_switching(key.server_id.as_deref()))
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
    if provider == live && !in_flight(state, &key) {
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

/// Applies a profile to the agent `target` belongs to: `bundle` when it runs on the
/// profile's provider, else `draft` as the switch its next message makes.
pub(super) fn apply_profile(
    state: &mut State,
    target: &ControlTarget,
    draft: DraftConfig,
    bundle: AgentConfigApply,
) {
    let Some(key) = owner(state, target) else {
        return;
    };
    let Some(agent) = session(state, &key) else {
        return;
    };
    if draft.provider.as_ref() != Some(&agent.config.provider) || in_flight(state, &key) {
        if state.supports_provider_switching(key.server_id.as_deref()) {
            stage(state, key, draft);
        }
        return;
    }
    clear(state, &key);
    if bundle != AgentConfigApply::default()
        && let Some(view) = controls_view_for_owner(state, &key)
    {
        apply_change_target(state, &view.target, ConfigChange::Apply(Box::new(bundle)));
    }
}

fn stage(state: &mut State, key: ComposerDraftKey, mut draft: DraftConfig) {
    let key = key.of_agent();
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
        state.compose.drafts.remove(&key.of_agent());
    }
}

/// A message left with `key`'s staged provider.
pub(crate) fn dispatched(state: &mut State, key: &ComposerDraftKey) {
    let key = &key.of_agent();
    if let Some(draft) = state.compose.drafts.get(key) {
        state
            .compose
            .sent_switches
            .insert(key.clone(), draft.clone());
    }
}

/// The host has the switch now: the agent moved, or the message waits in the queue. A choice
/// made since it was sent is not lost (upstream `settleCommittedProviderSwitch`): settings of
/// the provider the agent moved to go to the agent, another provider stays staged.
pub(crate) fn delivered(state: &mut State, key: &ComposerDraftKey, queued: bool) {
    let key = &key.of_agent();
    let sent = state.compose.sent_switches.remove(key);
    let Some((sent, draft)) = sent.zip(state.compose.drafts.get(key).cloned()) else {
        return clear(state, key);
    };
    let choices = |draft: &DraftConfig| {
        (
            draft.provider.clone(),
            draft.model.clone(),
            draft.mode_id.clone(),
            draft.thinking_option_id.clone(),
            draft.profile_options.clone(),
            draft.options.clone(),
        )
    };
    if choices(&sent) == choices(&draft) {
        return clear(state, key);
    }
    let Some(provider) = sent.provider.clone().filter(|_| !queued) else {
        return;
    };
    // The agent's own update can still be on its way.
    if let Some(agent) = session_mut(state, key) {
        agent.config.provider.clone_from(&provider);
    }
    if draft.provider != sent.provider {
        return;
    }
    let config = edits(state, key, &sent, &draft);
    clear(state, key);
    if config == AgentConfigApply::default() {
        return;
    }
    send_edits(
        state,
        SwitchEdits {
            key: key.clone(),
            provider,
            config,
        },
    );
}

/// What was edited while a switch was on its way, for the provider the agent moved to.
#[derive(Clone, Debug)]
pub(crate) struct SwitchEdits {
    key: ComposerDraftKey,
    provider: String,
    config: AgentConfigApply,
}

fn send_edits(state: &mut State, edits: SwitchEdits) {
    let SwitchEdits {
        key,
        provider,
        config,
    } = edits.clone();
    // The next control change, which may be answered before the call returns.
    let seq = state.compose.next_seq;
    state.compose.switch_edits.insert(seq, edits);
    let change = ConfigChange::Apply(Box::new(config));
    match &key.server_id {
        Some(server_id) => {
            change_remote_agent_config(state, server_id, &key.agent_id, &provider, change);
        }
        None => change_agent_config(state, &key.agent_id, &provider, change),
    }
    if state.compose.next_seq == seq {
        // Nothing was sent, so nothing answers.
        state.compose.switch_edits.remove(&seq);
    }
}

/// Takes the answer to control change `seq`. The composer keeps edits the host refused, to
/// try them again: then the error is shown there.
pub(super) fn edits_answered(state: &mut State, seq: u64, error: Option<&str>) -> bool {
    let Some((edits, message)) = state.compose.switch_edits.remove(&seq).zip(error) else {
        return false;
    };
    let key = edits.key.clone();
    state
        .compose
        .failed_edits
        .insert(key, (edits, message.to_owned()));
    true
}

pub(crate) fn failed_edits<'a>(state: &'a State, key: &ComposerDraftKey) -> Option<&'a str> {
    let (_, message) = state.compose.failed_edits.get(&key.of_agent())?;
    Some(message)
}

pub(crate) fn retry_failed_edits(state: &mut State, key: &ComposerDraftKey) {
    if state.is_connected()
        && let Some((edits, _)) = state.compose.failed_edits.remove(&key.of_agent())
    {
        send_edits(state, edits);
    }
}

pub(crate) fn dismiss_failed_edits(state: &mut State, key: &ComposerDraftKey) {
    state.compose.failed_edits.remove(&key.of_agent());
}

/// What the user changed between two drafts of one provider.
fn edits(
    state: &State,
    key: &ComposerDraftKey,
    sent: &DraftConfig,
    draft: &DraftConfig,
) -> AgentConfigApply {
    let view = |draft| draft_controls(state, draft, ControlTarget::Switch(key.clone()));
    let (before, after) = (view(sent), view(draft));
    let mut config = AgentConfigApply::default();
    let model = sent.model != draft.model;
    if model && before.model_id != after.model_id {
        config.model_id = nullable(after.model_id);
    }
    if (model || sent.thinking_option_id != draft.thinking_option_id)
        && before.thinking_id != after.thinking_id
        && let Some(thinking) = after.thinking_id
    {
        config.thinking_option_id = OptionalNullable::Value(thinking);
    }
    if sent.mode_id != draft.mode_id && before.mode_id != after.mode_id {
        config.mode_id = after.mode_id;
    }
    let mut options = ProviderOptions::new();
    // A profile starts the options over, so what it takes back must be compared as well.
    let restarted = sent
        .options
        .keys()
        .any(|key| !draft.options.contains_key(key));
    if restarted || sent.profile_options != draft.profile_options {
        let had = sent.creation_options(&before.toggles);
        options = draft.creation_options(&after.toggles);
        options.retain(|key, value| had.get(key) != Some(value));
    }
    for (key, value) in &draft.options {
        if sent.options.get(key) != Some(value) {
            options.insert(key.clone(), (*value).into());
        }
    }
    config.options = (!options.is_empty()).then_some(options);
    config
}

fn nullable(value: Option<String>) -> OptionalNullable<String> {
    match value {
        Some(value) => OptionalNullable::Value(value),
        None => OptionalNullable::Null,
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

/// A running agent that once came from Codex, and whose next message takes it back.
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
    let marker = TimelineEntry {
        id: "switched".into(),
        kind: TimelineKind::System,
        title: "プロバイダーの切り替え".into(),
        body: "Codex から Claude に切り替えました".into(),
        marker: Some(TimelineMarker::ProviderSwitch(Arc::new(ProviderMove {
            from: ("codex".into(), Some("gpt-6".into())),
            to: ("claude".into(), Some("claude-opus-5-5".into())),
            context: paseo_protocol::ProviderSwitchContext {
                included_items: 42,
                truncated: true,
                char_count: 118_204,
                budget_chars: 120_000,
                omitted_reasons: Some(vec!["tail_window_limit".into(), "char_budget".into()]),
            },
        }))),
        ..TimelineEntry::default()
    };
    state.timeline_expanded.insert(marker.id.clone());
    let agent_id = state.selected_agent.clone();
    if let Some(agent) = state.agent_by_id_mut(&agent_id) {
        agent.timeline.push(marker);
    }
    if let Some(view) = controls_view(state) {
        select_model(state, &view.target, "codex", "gpt-6");
    }
}
