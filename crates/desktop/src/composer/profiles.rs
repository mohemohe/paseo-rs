//! Saved profiles belong to the host an agent runs on. Applying one copies its values.
use paseo_core::config::AgentProfile;
use serde_json::Value;

use super::{
    AgentConfigApply, BridgeCommand, ComposerDraftKey, ComposerStore, ControlTarget, DraftConfig,
    HashSet, Lang, ListedControls, OptionalNullable, ProviderCatalog, ProviderOptions, State,
    ToggleControl, controls_view, ensure_draft_controls, localized_thinking_label, mode_label,
    provider_label, provider_switch,
};

pub(crate) fn update_profiles(state: &mut State, server_id: &str, config: &Value) {
    let profiles = config["agentProfiles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| serde_json::from_value(entry.clone()).ok())
        .collect();
    state
        .compose
        .host_profiles
        .insert(server_id.to_owned(), profiles);
    show_profiles(state);
}

/// The host of the agent on screen.
fn shown_host(state: &State) -> Option<String> {
    let remote = state.remote_agent.as_ref().map(|view| &*view.server_id);
    remote
        .or_else(|| crate::state::displayed_host(state))
        .map(str::to_owned)
}

pub(super) fn show_profiles(state: &mut State) {
    let host = shown_host(state);
    state.compose.profiles = host
        .and_then(|host| state.compose.host_profiles.get(&host).cloned())
        .unwrap_or_default();
}

/// The connection reads the manager's config by itself; another host's is asked for.
pub(super) fn request_profiles(state: &mut State) {
    let Some(server_id) =
        shown_host(state).filter(|host| Some(&**host) != crate::state::host_id(state))
    else {
        return;
    };
    if !state.compose.host_profiles.contains_key(&server_id)
        && let Some(commands) = &state.bridge_commands
    {
        let _ = commands.send(BridgeCommand::FetchRemoteSettings { server_id });
    }
}

/// Opens the profile settings of the host whose profiles are offered.
pub(crate) fn edit_profiles(state: &mut State) {
    let host = shown_host(state).filter(|host| Some(&**host) != crate::state::host_id(state));
    crate::state::open_settings(state);
    state.select_settings_host(host);
    crate::state::select_settings_section(state, crate::state::SettingsSection::AgentProfiles);
}

impl ComposerStore {
    pub(crate) fn applicable_profiles(
        &self,
    ) -> impl Iterator<Item = (&AgentProfile, &ProviderCatalog)> {
        let mut seen = HashSet::new();
        self.profiles.iter().filter_map(move |profile| {
            let catalog = self.catalogue(profile.provider.trim())?;
            (catalog.error.is_none()
                && (!catalog.loading || !catalog.models.is_empty())
                && seen.insert(&profile.id))
            .then_some((profile, catalog))
        })
    }
}

fn trimmed(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

pub(crate) fn profile_summary(
    lang: Lang,
    profile: &AgentProfile,
    catalog: &ProviderCatalog,
) -> String {
    let mut parts = vec![provider_label(Some(catalog))];
    if let Some(id) = trimmed(&profile.model) {
        parts.push(
            catalog
                .model(id)
                .map_or(id, |model| &model.label)
                .to_owned(),
        );
    }
    if let Some(id) = trimmed(&profile.mode_id) {
        parts.push(
            catalog
                .modes
                .iter()
                .find(|mode| mode.id == id)
                .map_or_else(|| id.to_owned(), mode_label),
        );
    }
    if let Some(id) = trimmed(&profile.thinking_option_id) {
        parts.push(localized_thinking_label(lang, id, ""));
    }
    parts.join(" · ")
}

impl DraftConfig {
    pub(crate) fn is_fork(&self) -> bool {
        self.fork.as_ref().is_some_and(|setup| setup.from_agent)
    }

    pub(super) fn reset_provider(&mut self, provider: &str, defaults: &Value) {
        // A fresh workspace keeps its checkout form when its initial agent changes provider.
        if let Some(setup) = &mut self.fork {
            setup.provider = provider.to_owned();
        }
        self.provider = Some(provider.to_owned());
        self.defaults.clone_from(defaults);
        self.model = None;
        self.mode_id = None;
        self.thinking_option_id = None;
        self.options.clear();
        self.plugin_options.clear();
        self.drawn_controls.clear();
        self.select_controls.clear();
        self.resolved_options = None;
        self.profile_system_prompt = None;
        self.profile_options.clear();
    }

    pub(super) fn list_controls(&mut self, controls: ListedControls) {
        let ListedControls {
            toggles, selects, ..
        } = controls;
        let toggled = toggles.iter().map(|toggle| &toggle.key);
        self.drawn_controls.extend(toggled.chain(&selects).cloned());
        self.controls = toggles;
        self.select_controls = selects;
    }

    /// The value this provider's option had last, unless the draft started with one.
    pub(super) fn remembered_option(&self, key: &str) -> Option<bool> {
        let seeded = self.profile_options.contains_key(key)
            || self.plugin_options.contains_key(key)
            || self
                .fork
                .as_ref()
                .is_some_and(|setup| setup.options.contains_key(key));
        if seeded {
            return None;
        }
        let provider = self.controls_provider.as_deref()?;
        self.defaults["providerPreferences"][provider]["options"][key].as_bool()
    }

    pub(super) fn creation_options(&self, toggles: &[ToggleControl]) -> ProviderOptions {
        let mut options: ProviderOptions = self
            .profile_options
            .iter()
            .filter(|(_, value)| !value.is_null())
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        for toggle in toggles {
            if let Some(value) = self.remembered_option(&toggle.key) {
                options.insert(toggle.key.clone(), Value::Bool(value));
            }
        }
        for (key, value) in &self.options {
            if self.is_fork() || toggles.iter().any(|toggle| &toggle.key == key) {
                options.insert(key.clone(), Value::Bool(*value));
            }
        }
        // A `null` also takes back what a fork starts with. What belongs to a control waits for a
        // model that has it; an option that never had one always applies.
        let applies = |key: &String| {
            !self.drawn_controls.contains(key)
                || self.select_controls.contains(key)
                || toggles.iter().any(|toggle| toggle.key == *key)
        };
        let plugin = self.plugin_options.iter().filter(|(key, _)| applies(key));
        options.extend(plugin.map(|(key, value)| (key.clone(), value.clone())));
        options
    }

    /// The options the draft's agent will be created with, including the fork's seed options
    /// (upstream `ownDraftOptions`), so its controls are listed with the settings it submits.
    pub(super) fn draft_creation_options(&self, toggles: &[ToggleControl]) -> ProviderOptions {
        merge_creation_options(
            self.fork
                .as_ref()
                .map(|setup| setup.options.clone())
                .unwrap_or_default(),
            self.creation_options(toggles),
        )
    }
}

/// The options an agent is created with: `seed` (a fork's options) overlaid with `options`,
/// with null removals dropped. Creation and the draft's controls query share this.
pub(crate) fn merge_creation_options(
    seed: ProviderOptions,
    options: ProviderOptions,
) -> ProviderOptions {
    let mut merged = seed;
    merged.extend(options);
    merged.retain(|_, value| !value.is_null());
    merged
}

/// Sets up what `target`'s controls belong to: a new agent's draft, or a running agent.
pub(crate) fn apply_profile(state: &mut State, target: &ControlTarget, id: &str) {
    if matches!(target, ControlTarget::Draft(_)) {
        apply_to_draft(state, id);
    } else {
        apply_to_agent(state, target, id);
    }
}

fn find<'a>(state: &'a State, id: &str) -> Option<(&'a AgentProfile, Option<String>)> {
    let (profile, catalog) = state
        .compose
        .applicable_profiles()
        .find(|(p, _)| p.id == id)?;
    let model = trimmed(&profile.model).and_then(|id| {
        if catalog.models.is_empty() {
            Some(id.to_owned())
        } else {
            catalog.model(id).map(|m| m.id.clone())
        }
    });
    Some((profile, model))
}

fn seed_options(profile: &AgentProfile) -> serde_json::Map<String, Value> {
    let mut options = profile.feature_values.clone().unwrap_or_default();
    options.extend(profile.options.clone().unwrap_or_default());
    options
}

/// A running agent takes the settings of a profile of its own provider; a profile of another
/// provider waits for the next message, which moves the agent there.
fn apply_to_agent(state: &mut State, target: &ControlTarget, id: &str) {
    crate::state::set_open_menu(state, None);
    let Some((profile, model)) = find(state, id) else {
        return;
    };
    let provider = profile.provider.trim().to_owned();
    let mode_id = trimmed(&profile.mode_id)
        .filter(|id| {
            state
                .compose
                .catalogue(&provider)
                .is_some_and(|catalog| catalog.modes.iter().any(|mode| mode.id == *id))
        })
        .map(str::to_owned);
    let options = seed_options(profile);
    let given = |value: &Option<String>| match trimmed(value) {
        Some(value) => OptionalNullable::Value(value.to_owned()),
        None => OptionalNullable::Missing,
    };
    let bundle = AgentConfigApply {
        model_id: given(&profile.model),
        mode_id: mode_id.clone(),
        thinking_option_id: given(&profile.thinking_option_id),
        feature_values: None,
        options: (!options.is_empty()).then(|| options.clone().into_iter().collect()),
    };
    let draft = DraftConfig {
        provider: Some(provider),
        model,
        mode_id,
        thinking_option_id: trimmed(&profile.thinking_option_id).map(str::to_owned),
        profile_options: options,
        ..DraftConfig::default()
    };
    provider_switch::apply_profile(state, target, draft, bundle);
}

fn apply_to_draft(state: &mut State, id: &str) {
    let Some(key) = state
        .selected_composer_key()
        .filter(ComposerDraftKey::is_draft)
    else {
        return;
    };
    if state.compose.creating.contains_key(&key)
        || state
            .compose
            .drafts
            .get(&key)
            .is_some_and(DraftConfig::is_fork)
    {
        return;
    }
    let Some((profile, model)) = find(state, id) else {
        return;
    };
    let profile = profile.clone();
    let provider = profile.provider.trim();
    let draft = state.compose.drafts.entry(key.clone()).or_default();
    draft.reset_provider(provider, state.prefs.create_agent_preferences());
    draft.model = model;
    draft.profile_system_prompt = trimmed(&profile.system_prompt).map(str::to_owned);
    draft.profile_options = seed_options(&profile);

    // Resolve the model first so effort validation and fallbacks use the same preferences
    // and offered choices as a manual pick. Freeze the result on this draft.
    let Some(view) = controls_view(state) else {
        return;
    };
    let draft = state.compose.drafts.get_mut(&key).expect("selected draft");
    draft.model = view.model_id;
    draft.mode_id = trimmed(&profile.mode_id)
        .filter(|id| view.modes.iter().any(|mode| mode.id == *id))
        .map(str::to_owned)
        .or(view.mode_id);
    draft.thinking_option_id = trimmed(&profile.thinking_option_id)
        .filter(|id| view.thinking.iter().any(|choice| choice.id == *id))
        .map(str::to_owned)
        .or(view.thinking_id);
    state.prefs.remember_agent_choices(
        provider,
        draft.model.as_deref(),
        draft.mode_id.as_deref(),
        draft
            .model
            .as_deref()
            .zip(draft.thinking_option_id.as_deref()),
    );
    crate::state::set_open_menu(state, None);
    ensure_draft_controls(state);
}
