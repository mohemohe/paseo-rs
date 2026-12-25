//! Transient attachment search. A reply belongs to one open picker and one query only.
use super::*;
use crate::state::split_host_plugin;
use paseo_plugin_ui::AttachmentSourceContribution;
use paseo_protocol::{ForgeSearchItem, ForgeSearchRequest};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Search {
    Forge(ForgeSearchRequest, Option<String>, Option<String>),
    Plugin {
        plugin_id: String,
        method: String,
        output: Option<paseo_plugin_ui::PluginSchemaShape>,
        query: String,
        request_id: String,
    },
}
impl Search {
    pub(crate) fn id(&self) -> &str {
        match self {
            Self::Forge(r, ..) => &r.request_id,
            Self::Plugin { request_id, .. } => request_id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Items {
    Forge(Vec<ForgeSearchItem>),
    Plugin(Vec<PluginAttachmentItem>),
}

#[derive(Clone)]
pub(crate) enum Source {
    Forge(String),
    Plugin(String, Box<AttachmentSourceContribution>),
}

pub(crate) struct Resources {
    pub owner: ComposerDraftKey,
    pub source: Source,
    pub results: Option<Result<Items, String>>,
    deadline: Option<Instant>,
    pending: Option<String>,
}

pub(crate) fn open(state: &mut State, source: Source) {
    let Some(owner) = state.selected_composer_key() else {
        return;
    };
    // Forge search reads the local workspace's checkout; do nothing for a remote composer until
    // that search can be routed to its host (#581).
    if owner.is_remote() && matches!(source, Source::Forge(_)) {
        return;
    }
    crate::state::set_open_menu(state, Some(ShellMenu::ComposerResources));
    state.compose.picker.resources = Some(Resources {
        owner,
        source,
        results: None,
        deadline: None,
        pending: None,
    });
    if state.live_mode {
        dispatch(state);
    }
}

pub(crate) fn edited(state: &mut State, tx: &mut Tx) {
    if let Some(r) = state.compose.picker.resources.as_mut() {
        r.results = None;
        r.pending = None;
        let delay = Duration::from_millis(180);
        r.deadline = Some(Instant::now() + delay);
        tx.wake_after(delay);
    }
}

pub(crate) fn poll(state: &mut State, tx: &mut Tx) -> bool {
    let Some(r) = &state.compose.picker.resources else {
        return false;
    };
    if state.open_menu != Some(ShellMenu::ComposerResources)
        || state.selected_composer_key().as_ref() != Some(&r.owner)
    {
        state.compose.picker.resources = None;
        if state.open_menu == Some(ShellMenu::ComposerResources) {
            crate::state::set_open_menu(state, None);
        }
        return true;
    }
    let Some(deadline) = r.deadline else {
        return false;
    };
    if let Some(delay) = deadline.checked_duration_since(Instant::now()) {
        tx.wake_after(delay);
        return false;
    }
    dispatch(state);
    true
}

fn dispatch(state: &mut State) {
    let picker = &mut state.compose.picker;
    let Some(r) = &mut picker.resources else {
        return;
    };
    r.deadline = None;
    let query = picker.query.text.trim().to_owned();
    let request_id = paseo_client::new_request_id();
    r.pending = Some(request_id.clone());
    let search = match &r.source {
        Source::Forge(cwd) => {
            let workspace = state
                .workspaces
                .iter()
                .filter(|w| !w.path.is_empty() && std::path::Path::new(cwd).starts_with(&w.path))
                .max_by_key(|w| w.path.len());
            Search::Forge(
                ForgeSearchRequest {
                    cwd: cwd.clone(),
                    query,
                    limit: Some(20),
                    kinds: None,
                    request_id,
                },
                workspace.and_then(|w| w.forge.clone()),
                workspace.and_then(|w| Some(w.forge_web.as_ref()?.host.clone())),
            )
        }
        Source::Plugin(plugin_id, source) => Search::Plugin {
            plugin_id: plugin_id.clone(),
            method: source.method.clone(),
            output: source.output.clone(),
            query,
            request_id,
        },
    };
    if !state
        .bridge_commands
        .as_ref()
        .is_some_and(|c| c.send(BridgeCommand::SearchAttachments(search)).is_ok())
    {
        r.results = Some(Err(
            tr(state.settings.lang(), "ホストが接続されていません").into()
        ));
        r.pending = None;
    }
}

pub(crate) fn finish(state: &mut State, id: String, results: Result<Items, String>) {
    if let Some(r) = state.compose.picker.resources.as_mut()
        && r.pending.as_ref() == Some(&id)
    {
        r.pending = None;
        r.results = Some(results);
    }
}

impl Resources {
    pub(crate) fn selected(&self, state: &State, index: usize) -> Option<u64> {
        use paseo_protocol::forge::ForgeSearchItemKind;
        state
            .compose
            .attachments
            .get(&self.owner)?
            .iter()
            .find_map(|a| {
                let AttachmentKind::Restored {
                    value, source_id, ..
                } = &a.kind
                else {
                    return None;
                };
                let matches = match (
                    &self.source,
                    self.results.as_ref()?.as_ref().ok()?,
                    value.as_ref(),
                ) {
                    (
                        Source::Forge(_),
                        Items::Forge(items),
                        AgentAttachment::ForgeIssue { number, .. },
                    ) => {
                        items.get(index)?.kind == ForgeSearchItemKind::Issue
                            && items[index].number == *number
                    }
                    (
                        Source::Forge(_),
                        Items::Forge(items),
                        AgentAttachment::ForgeChangeRequest { number, .. },
                    ) => {
                        items.get(index)?.kind == ForgeSearchItemKind::ChangeRequest
                            && items[index].number == *number
                    }
                    (
                        Source::Plugin(id, source),
                        Items::Plugin(items),
                        AgentAttachment::Text {
                            external_resource: Some(meta),
                            ..
                        },
                    ) => {
                        meta.provider == *id
                            && meta.id == items.get(index)?.id
                            && match source_id {
                                Some(saved) => saved == &source.id,
                                // Queued messages only retain the provider label on the wire.
                                None => {
                                    meta.provider_label == source.title
                                        && !state
                                            .workspace_plugins()
                                            .filter(|plugin| {
                                                split_host_plugin(&plugin.plugin_id).0 == id
                                            })
                                            .flat_map(|plugin| &plugin.attachment_sources)
                                            .any(|other| {
                                                other.title == source.title && other.id != source.id
                                            })
                                }
                            }
                    }
                    _ => false,
                };
                matches.then_some(a.id)
            })
    }
}

pub(crate) fn select(state: &mut State, index: usize) {
    let Some(r) = &state.compose.picker.resources else {
        return;
    };
    let key = r.owner.clone();
    if state.selected_composer_key().as_ref() != Some(&key)
        || state.compose.creating.contains_key(&key)
    {
        return;
    }
    if let Some(id) = r.selected(state, index) {
        remove_attachment(state, id);
        crate::state::set_open_menu(state, None);
        return;
    }
    match (&r.source, &r.results) {
        (Source::Forge(_), Some(Ok(Items::Forge(items)))) => {
            let Some(item) = items.get(index).cloned() else {
                return;
            };
            attach_forge(state, &key, item);
        }
        (Source::Plugin(id, source), Some(Ok(Items::Plugin(items)))) => {
            let Some(item) = items.get(index).cloned() else {
                return;
            };
            let plugin_id = id.clone();
            let source_id = source.id.clone();
            let title = source.title.clone();
            attach_plugin(state, &key, plugin_id, source_id, title, item);
        }
        _ => return,
    }
    crate::state::set_open_menu(state, None);
}
