//! Shared row order for the composer model popover and keyboard navigation.
use std::collections::BTreeMap;

use crate::State;
use crate::autocomplete::score;
use crate::composer::{
    ControlTarget, ControlsView, ModelChoice, ProviderCatalog, profile_summary, provider_label,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModelRow {
    Favorites,
    Provider {
        provider: String,
        label: String,
    },
    Model {
        provider: String,
        id: String,
        label: String,
        favorite: bool,
        selected: bool,
    },
    Fold {
        provider: String,
        count: usize,
        curated: bool,
        expanded: bool,
    },
}

pub(crate) fn can_switch(state: &State, view: &ControlsView) -> bool {
    match &view.target {
        ControlTarget::Agent { .. } | ControlTarget::Remote { .. } => false,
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
    can_switch(state, view) && state.compose.applicable_profiles().next().is_some()
}

pub(crate) struct ProfileRow {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub provider: String,
    pub icon: Option<String>,
    pub color: Option<String>,
}

pub(crate) fn profile_rows(state: &State, view: &ControlsView, query: &str) -> Vec<ProfileRow> {
    if !can_switch(state, view) {
        return Vec::new();
    }
    let query = query.trim().to_lowercase();
    let mut rows: Vec<_> = state
        .compose
        .applicable_profiles()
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

pub(crate) fn rows(
    state: &State,
    view: &ControlsView,
    query: &str,
    folds: &BTreeMap<String, bool>,
) -> Vec<ModelRow> {
    let query = query.trim().to_lowercase();
    let favorites: BTreeMap<_, _> = state
        .prefs
        .favorite_models()
        .enumerate()
        .map(|(i, key)| (key, i))
        .collect();
    let mut pinned = BTreeMap::new();
    let mut sections = Vec::new();
    let mut matches = Vec::new();
    for catalog in providers(state, view) {
        let provider = &catalog.provider;
        let label = provider_label(Some(catalog));
        let selected = |model: &ModelChoice| {
            provider == &view.provider && view.model_id.as_ref() == Some(&model.id)
        };
        let favorite = |model: &ModelChoice| {
            favorites
                .get(&(provider.as_str(), model.id.as_str()))
                .copied()
        };
        let row = |model: &ModelChoice| ModelRow::Model {
            provider: provider.clone(),
            id: model.id.clone(),
            label: model.label.clone(),
            favorite: favorite(model).is_some(),
            selected: selected(model),
        };
        let Partition {
            primary,
            folded,
            curated,
        } = partition_models(catalog);
        if !query.is_empty() {
            for (model, hidden) in primary
                .into_iter()
                .map(|m| (m, false))
                .chain(folded.into_iter().map(|m| (m, true)))
            {
                if let Some(score) = search_score(
                    &query,
                    [&model.label, &model.id, &label],
                    model.description.as_deref(),
                ) {
                    matches.push(((score, hidden, model.label.to_lowercase()), row(model)));
                }
            }
            continue;
        }
        sections.push(ModelRow::Provider {
            provider: provider.clone(),
            label,
        });
        for model in primary.iter().chain(&folded) {
            if let Some(index) = favorite(model) {
                pinned.insert(index, row(model));
            }
        }
        sections.extend(primary.into_iter().map(row));
        if !folded.is_empty() {
            let expanded = folds
                .get(provider)
                .copied()
                .unwrap_or_else(|| folded.iter().any(|m| selected(m)));
            sections.push(ModelRow::Fold {
                provider: provider.clone(),
                count: folded.len(),
                curated,
                expanded,
            });
            if expanded {
                sections.extend(folded.into_iter().map(row));
            }
        }
    }
    if !query.is_empty() {
        matches.sort_by(|a, b| a.0.cmp(&b.0));
        return matches.into_iter().map(|(_, row)| row).collect();
    }
    if !pinned.is_empty() {
        sections.splice(
            0..0,
            std::iter::once(ModelRow::Favorites).chain(pinned.into_values()),
        );
    }
    sections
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
