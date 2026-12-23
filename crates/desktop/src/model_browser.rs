//! The composer model picker (upstream `model-browser-panes-view`): a rail of Profiles and
//! providers beside the open entry's list, or one list when there is a single provider. A query
//! replaces both panes with ranked results from every provider, folded models included.
use std::collections::BTreeMap;

use paseo_core::config::AgentProfile;

use crate::State;
use crate::autocomplete::score;
use crate::composer::{
    ControlTarget, ControlsView, ModelChoice, ProviderCatalog, profile_summary, provider_label,
};

/// The rail key of the Profiles entry; every other rail key is a provider id.
pub(crate) const PROFILES_RAIL: &str = "profiles";

/// The two-pane height, and the most a single pane grows to.
pub(crate) const MAX_HEIGHT: f32 = 392.;
const SINGLE_PANE_MIN_HEIGHT: f32 = 220.;
const SINGLE_PANE_CHROME_HEIGHT: f32 = 96.;
const LIST_ROW_HEIGHT: f32 = 36.;

/// The fold a provider's hidden models sit behind (upstream `ModelFoldKind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FoldKind {
    /// Legacy releases behind 以前のモデル.
    Older,
    /// Models left out of the provider's shown list, behind すべてのモデル.
    All,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Ready,
    Loading,
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RailItem {
    Profiles,
    Provider {
        provider: String,
        label: String,
        status: Status,
        /// The first errored provider after working ones; the rail draws a divider above it.
        starts_error_group: bool,
    },
}

impl RailItem {
    pub(crate) fn key(&self) -> &str {
        match self {
            RailItem::Profiles => PROFILES_RAIL,
            RailItem::Provider { provider, .. } => provider,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Item {
    Model {
        provider: String,
        provider_label: String,
        id: String,
        label: String,
        description: Option<String>,
        /// Search only: the fold this model sits behind while browsing.
        tag: Option<FoldKind>,
        selected: bool,
    },
    Fold {
        provider: String,
        kind: FoldKind,
        count: usize,
        expanded: bool,
    },
    Profile(ProfileRow),
    CreateProfile,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Pane {
    Provider {
        provider: String,
        label: String,
        status: Status,
        /// Single-pane only: profiles listed above the provider's models.
        profiles: Vec<Item>,
        models: Vec<Item>,
    },
    Profiles(Vec<Item>),
    Search {
        profiles: Vec<Item>,
        models: Vec<Item>,
    },
    NoMatches(String),
}

/// What the picker draws for the current query, rail entry and folds.
#[derive(Debug)]
pub(crate) struct Projection {
    pub two_pane: bool,
    pub rail: Vec<RailItem>,
    pub rail_key: String,
    /// Whether the rail has keyboard focus; never while searching or in a single pane.
    pub rail_focus: bool,
    pub pane: Pane,
    /// The popover keeps one height while open, so switching providers never moves it.
    pub height: f32,
}

impl Projection {
    pub(crate) fn searching(&self) -> bool {
        matches!(self.pane, Pane::Search { .. } | Pane::NoMatches(_))
    }
}

pub(crate) fn can_switch(state: &State, view: &ControlsView) -> bool {
    match &view.target {
        ControlTarget::Agent { .. } | ControlTarget::Remote { .. } | ControlTarget::Switch(_) => {
            crate::composer::provider_switch::can_choose_provider(state, &view.target)
        }
        ControlTarget::Draft(key) => state
            .compose
            .drafts
            .get(key)
            .is_none_or(|draft| !draft.is_fork()),
    }
}

fn providers<'a>(
    state: &'a State,
    view: &'a ControlsView,
) -> impl Iterator<Item = &'a ProviderCatalog> {
    let switch = can_switch(state, view);
    state
        .compose
        .provider_catalogues()
        .iter()
        .filter(move |catalog| {
            (switch || catalog.provider == view.provider)
                && catalog.error.is_none()
                && !catalog.models.is_empty()
        })
}

pub(crate) fn has_models(state: &State, view: &ControlsView) -> bool {
    providers(state, view).next().is_some() || has_profiles(state, view)
}

pub(crate) fn has_profiles(state: &State, view: &ControlsView) -> bool {
    takes_profiles(state, view) && offered_profiles(state, view).next().is_some()
}

/// The profiles are the connected host's, so an agent of another host cannot take them.
fn takes_profiles(state: &State, view: &ControlsView) -> bool {
    match &view.target {
        ControlTarget::Draft(_) => can_switch(state, view),
        ControlTarget::Agent { .. } => true,
        ControlTarget::Switch(key) => !key.is_remote(),
        ControlTarget::Remote { .. } => false,
    }
}

/// An agent that cannot change its provider takes the profiles of its own only.
fn offered_profiles<'a>(
    state: &'a State,
    view: &'a ControlsView,
) -> impl Iterator<Item = (&'a AgentProfile, &'a ProviderCatalog)> {
    let switch = can_switch(state, view);
    state
        .compose
        .applicable_profiles()
        .filter(move |(_, catalog)| switch || catalog.provider == view.provider)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProfileRow {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub provider: String,
    pub icon: Option<String>,
    pub color: Option<String>,
}

pub(crate) fn profile_rows(state: &State, view: &ControlsView, query: &str) -> Vec<ProfileRow> {
    if !takes_profiles(state, view) {
        return Vec::new();
    }
    let query = query.trim().to_lowercase();
    let mut rows: Vec<_> = offered_profiles(state, view)
        .filter_map(|(profile, catalog)| {
            let name = profile.name.trim();
            let summary = profile_summary(view.lang, profile, catalog);
            let rank = search_score(&query, [name], Some(&summary))?;
            Some((
                rank,
                ProfileRow {
                    id: profile.id.clone(),
                    name: name.to_owned(),
                    provider: catalog.provider.clone(),
                    icon: profile.icon.clone(),
                    color: profile.color.clone(),
                    summary,
                },
            ))
        })
        .collect();
    if !query.is_empty() {
        rows.sort_by_cached_key(|(rank, row)| (*rank, row.name.to_lowercase()));
    }
    rows.into_iter().map(|(_, row)| row).collect()
}

// Prefer matches that need fewer tokens from the description or summary.
fn search_score<const N: usize>(
    query: &str,
    names: [&str; N],
    description: Option<&str>,
) -> Option<(usize, usize, usize, usize)> {
    let names = names.map(str::to_lowercase);
    let description = description.map(str::to_lowercase);
    query
        .split_whitespace()
        .try_fold((0, 0, 0, 0), |(fallbacks, tiers, offsets, spans), token| {
            let primary = names.iter().filter_map(|field| score(token, field)).min();
            let (tier, offset, span) = primary.or_else(|| score(token, description.as_deref()?))?;
            Some((
                fallbacks + usize::from(primary.is_none()),
                tiers + usize::from(tier),
                offsets + offset,
                spans + span.max(token.encode_utf16().count()),
            ))
        })
}

struct Partition<'a> {
    primary: Vec<&'a ModelChoice>,
    folded: Vec<&'a ModelChoice>,
    curated: bool,
}

impl Partition<'_> {
    fn fold(&self) -> Option<FoldKind> {
        match (self.folded.is_empty(), self.curated) {
            (true, _) => None,
            (false, true) => Some(FoldKind::All),
            (false, false) => Some(FoldKind::Older),
        }
    }
}

fn partition_models(catalog: &ProviderCatalog) -> Partition<'_> {
    let mut primary = Vec::new();
    let mut folded = Vec::new();
    for model in &catalog.models {
        if let Some(rank) = catalog.shown_models.iter().position(|id| id == &model.id) {
            primary.push((rank, model));
        } else {
            folded.push(model);
        }
    }
    if !primary.is_empty() {
        primary.sort_by_key(|(rank, _)| *rank);
        return Partition {
            primary: primary.into_iter().map(|(_, model)| model).collect(),
            folded,
            curated: true,
        };
    }

    // Empty or stale preferences fall back to the older-releases fold.
    let has_current = catalog.models.iter().any(|model| !model.legacy);
    let (primary, folded) = folded
        .into_iter()
        .partition(|model| !has_current || !model.legacy);
    Partition {
        primary,
        folded,
        curated: false,
    }
}

fn status(catalog: &ProviderCatalog) -> Status {
    match &catalog.error {
        Some(message) => Status::Error(message.clone()),
        None if catalog.loading && catalog.models.is_empty() => Status::Loading,
        None => Status::Ready,
    }
}

/// The providers the picker lists: every provider while the composer can switch, otherwise only the
/// current one. Working providers come first and errored ones last (upstream
/// `orderProvidersForPicker`).
fn listed<'a>(state: &'a State, view: &ControlsView) -> Vec<&'a ProviderCatalog> {
    let switch = can_switch(state, view);
    let (working, errored): (Vec<_>, Vec<_>) = state
        .compose
        .provider_catalogues()
        .iter()
        .filter(|catalog| switch || catalog.provider == view.provider)
        .partition(|catalog| catalog.error.is_none());
    working.into_iter().chain(errored).collect()
}

/// The picker's transient state, owned by the composer's `Picker`.
pub(crate) struct PickerInput<'a> {
    pub query: &'a str,
    /// The open rail entry the user chose; `None` follows the current selection.
    pub rail: Option<&'a str>,
    pub rail_focus: bool,
    pub folds: &'a BTreeMap<String, bool>,
}

pub(crate) fn project(state: &State, view: &ControlsView, input: &PickerInput) -> Projection {
    let providers = listed(state, view);
    let profiles = takes_profiles(state, view).then(|| profile_rows(state, view, ""));
    let two_pane = providers.len() > 1;
    let rail: Vec<RailItem> = if two_pane {
        let working = providers.iter().any(|c| c.error.is_none());
        let first_error = providers.iter().position(|c| c.error.is_some());
        profiles
            .as_ref()
            .map(|_| RailItem::Profiles)
            .into_iter()
            .chain(
                providers
                    .iter()
                    .enumerate()
                    .map(|(i, c)| RailItem::Provider {
                        provider: c.provider.clone(),
                        label: provider_label(Some(c)),
                        status: status(c),
                        starts_error_group: working && Some(i) == first_error,
                    }),
            )
            .collect()
    } else {
        Vec::new()
    };
    let rail_key = if !two_pane {
        providers
            .first()
            .map_or(PROFILES_RAIL, |c| c.provider.as_str())
            .to_owned()
    } else {
        match input.rail {
            Some(key) if rail.iter().any(|item| item.key() == key) => key.to_owned(),
            Some(_) => rail.first().map_or(PROFILES_RAIL, RailItem::key).to_owned(),
            None => initial_rail(view, &providers, profiles.as_deref()),
        }
    };
    let query = input.query.trim().to_lowercase();
    let pane = if query.is_empty() {
        browse_pane(view, &providers, profiles, two_pane, &rail_key, input.folds)
    } else {
        search_pane(
            state,
            view,
            &providers,
            profiles.is_some(),
            &query,
            input.query.trim(),
        )
    };
    let height = if two_pane {
        MAX_HEIGHT
    } else {
        single_pane_height(state, view, &providers)
    };
    Projection {
        two_pane,
        rail_focus: two_pane && query.is_empty() && input.rail_focus,
        rail,
        rail_key,
        pane,
        height,
    }
}

fn initial_rail(
    view: &ControlsView,
    providers: &[&ProviderCatalog],
    profiles: Option<&[ProfileRow]>,
) -> String {
    if providers.iter().any(|c| c.provider == view.provider) {
        return view.provider.clone();
    }
    if profiles.is_some_and(|rows| !rows.is_empty()) {
        return PROFILES_RAIL.to_owned();
    }
    providers
        .iter()
        .find(|c| status(c) == Status::Ready)
        .or(providers.first())
        .map_or_else(|| PROFILES_RAIL.to_owned(), |c| c.provider.clone())
}

fn model_item(
    catalog: &ProviderCatalog,
    view: &ControlsView,
    model: &ModelChoice,
    tag: Option<FoldKind>,
) -> Item {
    Item::Model {
        provider: catalog.provider.clone(),
        provider_label: provider_label(Some(catalog)),
        id: model.id.clone(),
        label: model.label.clone(),
        description: model.description.clone(),
        tag,
        selected: catalog.provider == view.provider && view.model_id.as_ref() == Some(&model.id),
    }
}

fn browse_pane(
    view: &ControlsView,
    providers: &[&ProviderCatalog],
    profiles: Option<Vec<ProfileRow>>,
    two_pane: bool,
    rail_key: &str,
    folds: &BTreeMap<String, bool>,
) -> Pane {
    let profile_items = |rows: Vec<ProfileRow>| -> Vec<Item> {
        if rows.is_empty() {
            vec![Item::CreateProfile]
        } else {
            rows.into_iter().map(Item::Profile).collect()
        }
    };
    let Some(catalog) = providers.iter().find(|c| c.provider == rail_key) else {
        return Pane::Profiles(profiles.map(profile_items).unwrap_or_default());
    };
    let mut inline = Vec::new();
    let mut create = false;
    if !two_pane && let Some(rows) = profiles {
        create = rows.is_empty();
        inline = rows.into_iter().map(Item::Profile).collect();
    }
    let label = provider_label(Some(catalog));
    let status = status(catalog);
    let mut models = Vec::new();
    if status == Status::Ready {
        let partition = partition_models(catalog);
        let fold = partition.fold();
        models.extend(
            partition
                .primary
                .iter()
                .map(|m| model_item(catalog, view, m, None)),
        );
        if let Some(kind) = fold {
            let expanded = folds.get(&catalog.provider).copied().unwrap_or_else(|| {
                catalog.provider == view.provider
                    && partition
                        .folded
                        .iter()
                        .any(|m| view.model_id.as_ref() == Some(&m.id))
            });
            models.push(Item::Fold {
                provider: catalog.provider.clone(),
                kind,
                count: partition.folded.len(),
                expanded,
            });
            if expanded {
                models.extend(
                    partition
                        .folded
                        .iter()
                        .map(|m| model_item(catalog, view, m, None)),
                );
            }
        }
        if create {
            models.push(Item::CreateProfile);
        }
    }
    Pane::Provider {
        provider: catalog.provider.clone(),
        label,
        status,
        profiles: inline,
        models,
    }
}

fn search_pane(
    state: &State,
    view: &ControlsView,
    providers: &[&ProviderCatalog],
    offers_profiles: bool,
    query: &str,
    display: &str,
) -> Pane {
    let profiles: Vec<Item> = if offers_profiles {
        profile_rows(state, view, query)
            .into_iter()
            .map(Item::Profile)
            .collect()
    } else {
        Vec::new()
    };
    let mut matches = Vec::new();
    for catalog in providers {
        if status(catalog) != Status::Ready {
            continue;
        }
        let label = provider_label(Some(catalog));
        let partition = partition_models(catalog);
        let fold = partition.fold();
        let candidates = partition
            .primary
            .iter()
            .map(|m| (*m, None))
            .chain(partition.folded.iter().map(|m| (*m, fold)));
        for (model, tag) in candidates {
            // The closer match wins wherever the model sits; equal matches put shown models first.
            if let Some(score) = search_score(
                query,
                [&model.label, &model.id, &label],
                model.description.as_deref(),
            ) {
                matches.push((
                    (score, tag.is_some(), model.label.to_lowercase()),
                    model_item(catalog, view, model, tag),
                ));
            }
        }
    }
    matches.sort_by(|a, b| a.0.cmp(&b.0));
    let models: Vec<Item> = matches.into_iter().map(|(_, item)| item).collect();
    if profiles.is_empty() && models.is_empty() {
        return Pane::NoMatches(display.to_owned());
    }
    Pane::Search { profiles, models }
}

/// A single pane sizes to all its rows, profiles and folded models included.
fn single_pane_height(state: &State, view: &ControlsView, providers: &[&ProviderCatalog]) -> f32 {
    let provider_rows = providers.first().map_or(0, |catalog| {
        if status(catalog) != Status::Ready {
            return 0;
        }
        catalog.models.len() + usize::from(partition_models(catalog).fold().is_some())
    });
    let profile_rows = if takes_profiles(state, view) {
        match offered_profiles(state, view).count() {
            0 => 1,
            n => n + 2,
        }
    } else {
        0
    };
    (SINGLE_PANE_CHROME_HEIGHT + (provider_rows + profile_rows) as f32 * LIST_ROW_HEIGHT)
        .clamp(SINGLE_PANE_MIN_HEIGHT, MAX_HEIGHT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_rows_keep_appearance_and_fallback_provider() {
        let mut state = State::default();
        crate::state::open_new_agent_tab(&mut state);
        state.compose.profiles = serde_json::from_value(serde_json::json!([
            {"id":"a","name":"Build","provider":"claude","icon":"rocket","color":"violet"},
            {"id":"b","name":"Review","provider":" claude "}
        ]))
        .unwrap();
        let view = crate::composer::controls_view(&state).unwrap();
        let rows = profile_rows(&state, &view, "");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].icon.as_deref(), Some("rocket"));
        assert_eq!(rows[0].color.as_deref(), Some("violet"));
        assert_eq!(rows[1].provider, "claude");
        assert!(rows[1].icon.is_none() && rows[1].color.is_none());
    }

    fn partition_ids(shown: &[&str]) -> (Vec<String>, Vec<String>, bool) {
        let entry = serde_json::from_value(serde_json::json!({
            "provider":"claude", "status":"ready", "enabled":true,
            "shownModels": shown,
            "models":[
                {"provider":"claude","id":"a","label":"A"},
                {"provider":"claude","id":"b","label":"B","legacy":true},
                {"provider":"claude","id":"c","label":"C"},
                {"provider":"claude","id":"d","label":"D"}
            ]
        }))
        .unwrap();
        let catalog = crate::bridge_composer::provider_catalog(entry, None);
        let partition = partition_models(&catalog);
        let ids = |models: Vec<&ModelChoice>| models.into_iter().map(|m| m.id.clone()).collect();
        (
            ids(partition.primary),
            ids(partition.folded),
            partition.curated,
        )
    }

    #[test]
    fn shown_models_follow_saved_order_including_legacy() {
        let (primary, folded, curated) = partition_ids(&["d", "missing", "b"]);
        assert!(curated);
        assert_eq!(primary, ["d", "b"]);
        assert_eq!(folded, ["a", "c"]);
    }

    #[test]
    fn shown_models_empty_or_stale_keep_legacy_fold() {
        for shown in [&[][..], &["missing"][..]] {
            let (primary, folded, curated) = partition_ids(shown);
            assert!(!curated);
            assert_eq!(primary, ["a", "c", "d"]);
            assert_eq!(folded, ["b"]);
        }
    }
}
