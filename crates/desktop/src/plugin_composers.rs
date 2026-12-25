//! Composers and the New workspace screen as plugins read and command them (upstream
//! `plugins/composer-items` and `plugins/new-workspace-items`).
//!
//! [`crate::plugin_composer`] publishes the states with the mount; a runtime's commands come back
//! as [`PluginComposerCall`]s.
use std::collections::BTreeMap;

use paseo_plugin_ui::{
    HostCallError, PluginComposerCommand, PluginComposerRequest, PluginComposers,
    PluginTextSelection,
};
use rune::Tx;
use serde_json::{Value, json};

use crate::State;
use crate::composer::plugin::{self, AGENT_GONE, ChangeReply};
use crate::composer::{
    self, ConfigChange, NewWorkspaceForm, PluginAttachmentItem, WorkspaceIsolation,
};
use crate::state::{ActiveTab, ComposerDraftKey, Page, WorkspaceTab, WorkspaceTabSlot};

const LOCKED: &str = "The composer is locked while the agent is being created.";
const NOT_SHOWN: &str = "The composer is not on screen.";
const SCREEN_LOCKED: &str =
    "The New workspace screen is locked while the workspace is being created.";
const SCREEN_MOVED: &str = "The New workspace screen moved to another project or host; \
                            this item belongs to the previous one.";

/// What the runtimes know of the composers.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ComposerStates {
    composers: BTreeMap<String, ComposerState>,
    focused: Option<String>,
    new_workspace: Option<Value>,
}

#[derive(Clone, PartialEq, Eq)]
struct ComposerState {
    state: Value,
    /// A plugin sees only its own.
    attachments: Vec<(String, Value)>,
}

impl std::fmt::Debug for ComposerStates {
    /// Without the prompts.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ComposerStates")
            .field("composers", &self.composers.len())
            .field("focused", &self.focused)
            .finish_non_exhaustive()
    }
}

impl ComposerStates {
    /// What one plugin gets: the composer its toolbar items sit in, or `all` of them.
    pub(crate) fn for_plugin(
        &self,
        plugin_id: &str,
        toolbar: Option<&str>,
        all: bool,
    ) -> PluginComposers {
        let composers = self.composers.iter();
        let composers = composers
            .filter(|(id, _)| all || toolbar == Some(id.as_str()))
            .map(|(id, composer)| {
                let own = composer.attachments.iter();
                let own = own.filter(|(plugin, _)| plugin == plugin_id);
                let attachments: Vec<_> = own.map(|(_, item)| item).collect();
                let mut state = composer.state.clone();
                state["attachments"] = json!(attachments);
                (id.clone(), state.to_string())
            });
        PluginComposers {
            composers: composers.collect(),
            focused: self.focused.clone(),
            new_workspace: self.new_workspace.as_ref().map(Value::to_string),
        }
    }
}

/// A command of a plugin on its way to the UI, which answers it.
#[derive(Clone)]
pub struct PluginComposerCall {
    pub plugin_id: String,
    pub request: PluginComposerRequest,
    pub reply: ChangeReply,
}

impl PartialEq for PluginComposerCall {
    fn eq(&self, other: &Self) -> bool {
        self.plugin_id == other.plugin_id && self.request == other.request
    }
}

impl std::fmt::Debug for PluginComposerCall {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginComposerCall")
            .field("plugin_id", &self.plugin_id)
            .field("composer", &self.request.composer)
            .finish_non_exhaustive()
    }
}

/// The id plugins' composers go by.
pub(crate) fn composer_id(key: &ComposerDraftKey) -> String {
    if key.is_draft() {
        format!("{}\n{}", key.agent_id, key.workspace_id)
    } else if let Some(chat) = key.chat {
        format!("agent:{}\n{chat}", key.agent_id)
    } else {
        format!("agent:{}", key.agent_id)
    }
}

pub(crate) fn composer_key(state: &State, id: &str) -> Result<ComposerDraftKey, String> {
    if let Some(id) = id.strip_prefix("agent:") {
        let (agent, chat) = match id.split_once('\n') {
            Some((agent, chat)) => (agent, Some(chat)),
            None => (id, None),
        };
        let mut key = composer::provider_switch::agent_key(state, agent)
            .filter(|_| !state.pending_archives.contains_key(agent))
            .ok_or_else(|| AGENT_GONE.to_owned())?;
        if let Some(chat) = chat {
            let chat = chat.parse().ok();
            key.chat = Some(
                chat.filter(|id| state.chats.contains(*id))
                    .ok_or(NOT_SHOWN)?,
            );
        }
        return Ok(key);
    }
    let (draft, workspace) = id.split_once('\n').ok_or(NOT_SHOWN)?;
    let key = ComposerDraftKey::new(workspace, draft);
    let tab = |slot: &WorkspaceTabSlot| match slot {
        WorkspaceTabSlot::Other(
            WorkspaceTab::NewAgent { id } | WorkspaceTab::NewWorkspace { id },
        ) => key.draft_tab_id() == Some(*id),
        _ => false,
    };
    let layout = state.workspace_tabs.get(workspace);
    let mut panes = layout.into_iter().flat_map(|layout| layout.panes());
    if state.composer_is_selected(&key) || panes.any(|(pane, _)| pane.slots.iter().any(tab)) {
        Ok(key)
    } else {
        Err(NOT_SHOWN.into())
    }
}

/// The composer on the screen, unless it is that of another host's agent. A file or a terminal
/// in the focused pane has none.
pub(crate) fn shown(state: &State) -> Option<ComposerDraftKey> {
    let key = state.selected_composer_key()?;
    if key.chat.is_some() {
        return (!key.is_remote() && !state.chats.plain(&key)).then_some(key);
    }
    let composes = matches!(
        state.active_tab,
        ActiveTab::Agent
            | ActiveTab::Other(WorkspaceTab::NewAgent { .. } | WorkspaceTab::NewWorkspace { .. })
    );
    (state.page == Page::Workspace && composes && !key.is_remote()).then_some(key)
}

fn form<'a>(state: &'a State, key: &ComposerDraftKey) -> Option<&'a NewWorkspaceForm> {
    let setup = state.compose.drafts.get(key)?.fork.as_ref()?;
    setup.new_workspace.as_ref()
}

/// The New workspace screen being shown, and the target its items are mounted for: the screen
/// with its host and project.
pub(crate) fn new_workspace(state: &State) -> Option<(ComposerDraftKey, String)> {
    let key = shown(state)?;
    let project = &form(state, &key)?.project.id;
    let host = crate::state::displayed_host_id(state);
    let target = json!([key.workspace_id, key.agent_id, host, project]);
    Some((key, target.to_string()))
}

/// The states of the composer being shown, and of `all` running agents.
pub(crate) fn states(state: &State, all: bool) -> ComposerStates {
    let mut composers = BTreeMap::new();
    let mut add = |key: ComposerDraftKey| {
        if let Some(composer) = composer_state(state, &key) {
            composers.insert(composer_id(&key), composer);
        }
    };
    if all {
        for workspace in &state.workspaces {
            for agent in &workspace.agents {
                if !state.pending_archives.contains_key(&agent.id) {
                    add(ComposerDraftKey::new(&workspace.id, &agent.id));
                }
            }
        }
    }
    let shown = shown(state);
    let focused = match &shown {
        Some(key) if key.chat.is_some() => Some(composer_id(key)),
        Some(_) => crate::plugin_shortcuts::location(state)
            .agent_id
            .map(|agent| format!("agent:{agent}")),
        None => None,
    };
    if let Some(key) = shown {
        add(key);
    }
    ComposerStates {
        composers,
        focused,
        new_workspace: new_workspace_state(state),
    }
}

fn composer_state(state: &State, key: &ComposerDraftKey) -> Option<ComposerState> {
    let settings = plugin::settings(state, key)?;
    let context = if !key.is_draft() {
        "agent"
    } else if form(state, key).is_some() {
        "new-workspace"
    } else {
        "draft"
    };
    let attachments = composer::plugin_items(state, key).map(|(plugin, source, item)| {
        let item = json!({"sourceId": source, "item": item});
        (plugin.to_owned(), item)
    });
    Some(ComposerState {
        state: json!({
            "context": context,
            "prompt": state.saved_composer_text(key),
            "agent": {
                "provider": settings.provider,
                "model": settings.model,
                "mode": settings.mode,
                "thinking": settings.thinking,
                "options": settings.options,
                "metadata": settings.metadata,
            },
            "locked": state.compose.creating.contains_key(key),
        }),
        attachments: attachments.collect(),
    })
}

fn new_workspace_state(state: &State) -> Option<Value> {
    let (key, target) = new_workspace(state)?;
    let form = form(state, &key)?;
    let project = &form.project;
    let base = match &form.worktree.pull_request {
        Some((number, _)) => Some(json!({"type": "change-request", "number": number})),
        None => form
            .resolved_ref()
            .map(|name| json!({"type": "branch", "name": name})),
    };
    let isolation = match form.isolation {
        WorkspaceIsolation::Directory => "local",
        WorkspaceIsolation::Worktree => "worktree",
    };
    let branch = Some(&form.worktree.branch_name).filter(|name| !name.is_empty());
    Some(json!({
        "target": target,
        "locked": state.compose.creating.contains_key(&key),
        "host": {
            "id": crate::state::displayed_host_id(state),
            "label": crate::state::displayed_host_label(state),
        },
        "project": (!project.id.is_empty())
            .then(|| json!({"id": project.id, "name": project.name})),
        "isolation": isolation,
        "baseRef": base,
        "branch": branch,
        "metadata": form.metadata,
    }))
}

/// Runs a plugin's command and answers it, at once or when the host did.
pub(crate) fn run(state: &mut State, tx: &mut Tx, call: PluginComposerCall) {
    use PluginComposerCommand as Command;
    let PluginComposerCall {
        plugin_id,
        request: PluginComposerRequest { composer, command },
        reply,
    } = call;
    // Attachments name the plugin as its host does.
    let plugin_id = crate::state::split_host_plugin(&plugin_id).0;
    let done = match command {
        Command::SetIsolation { .. }
        | Command::SetBaseRef { .. }
        | Command::SetBranch { .. }
        | Command::SetWorkspaceMetadata { .. } => set_up(state, &composer, command),
        command => match composer_key(state, &composer) {
            Ok(key) => {
                let locked = state.compose.creating.contains_key(&key);
                if locked && !matches!(command, Command::Focus { .. }) {
                    Err(LOCKED.into())
                } else {
                    let Some(done) =
                        change_composer(state, tx, plugin_id, &key, command, reply.clone())
                    else {
                        return;
                    };
                    done
                }
            }
            Err(error) => Err(error),
        },
    };
    reply.complete(done.map_err(HostCallError::new));
}

/// Returns nothing for a change whose outcome `reply` hears.
fn change_composer(
    state: &mut State,
    tx: &mut Tx,
    plugin_id: &str,
    key: &ComposerDraftKey,
    command: PluginComposerCommand,
    reply: ChangeReply,
) -> Option<Result<(), String>> {
    use PluginComposerCommand as Command;
    let change = match command {
        Command::SetPrompt { text } => {
            state.set_composer_text(key, text);
            if state.composer_is_shown(key) {
                state.composer_changed_for(key, tx);
            }
            return Some(Ok(()));
        }
        Command::InsertText { text } => {
            if state.composer_is_shown(key) {
                state.composer_mut_for(key).insert(&text);
                state.composer_changed_for(key, tx);
            } else {
                let text = state.saved_composer_text(key).into_owned() + &text;
                state.set_composer_text(key, text);
            }
            return Some(Ok(()));
        }
        Command::Focus { selection } => return Some(focus(state, tx, key, selection)),
        Command::AddAttachment {
            source_id,
            source_title,
            item,
        } => {
            let item: PluginAttachmentItem = match serde_json::from_value(item) {
                Ok(item) => item,
                Err(error) => return Some(Err(format!("Invalid attachment item: {error}"))),
            };
            let attached = composer::plugin_items(state, key).any(|(plugin, source, known)| {
                (plugin, source, &known.id) == (plugin_id, source_id.as_str(), &item.id)
            });
            if !attached {
                let plugin_id = plugin_id.to_owned();
                composer::attach_plugin(state, key, plugin_id, source_id, source_title, item);
            }
            return Some(Ok(()));
        }
        Command::RemoveAttachment { source_id, item_id } => {
            composer::detach_plugin(state, key, plugin_id, &source_id, &item_id);
            return Some(Ok(()));
        }
        Command::SetProvider { provider } => {
            return Some(plugin::set_provider(state, key, &provider));
        }
        Command::SetOptions { patch } => {
            plugin::set_options(state, key, patch, reply);
            return None;
        }
        Command::SetMetadata { patch } => {
            plugin::set_metadata(state, key, patch, reply);
            return None;
        }
        Command::SetModel { model } => ConfigChange::Model(Some(model)),
        Command::SetMode { mode } => ConfigChange::Mode(mode),
        Command::SetThinking { thinking } => ConfigChange::Thinking(Some(thinking)),
        // `run` sent these to the New workspace screen.
        Command::SetIsolation { .. }
        | Command::SetBaseRef { .. }
        | Command::SetBranch { .. }
        | Command::SetWorkspaceMetadata { .. } => return Some(Err(SCREEN_MOVED.into())),
    };
    plugin::change(state, key, change, reply);
    None
}

/// Puts the cursor in the composer. That of a running agent is brought on the screen; a draft
/// has to be there already.
pub(crate) fn focus(
    state: &mut State,
    tx: &mut Tx,
    key: &ComposerDraftKey,
    selection: Option<PluginTextSelection>,
) -> Result<(), String> {
    if key.is_draft() {
        if state.page != Page::Workspace || !state.activate_composer_owner(key) {
            return Err(NOT_SHOWN.into());
        }
    } else if key.chat.is_some() {
        if !state.activate_composer_owner(key) {
            return Err(NOT_SHOWN.into());
        }
    } else if shown(state).as_ref() != Some(key) {
        let host = crate::state::displayed_host_id(state);
        crate::sidebar_actions::open_plugin_agent(state, &host, &key.agent_id);
        if shown(state).as_ref() != Some(key) {
            return Err("The composer did not come on screen.".into());
        }
    }
    let editor = state.composer_mut_for(key);
    if let Some(PluginTextSelection { start, end }) = selection {
        let start = byte_offset(&editor.text, start);
        let end = byte_offset(&editor.text, end);
        editor.set_selection(start, end);
    }
    tx.focus(state.composer_input_key(key), false);
    Ok(())
}

/// The byte `units` UTF-16 units into `text`, or its end.
fn byte_offset(text: &str, units: usize) -> usize {
    let mut seen = 0;
    for (at, c) in text.char_indices() {
        if seen >= units {
            return at;
        }
        seen += c.len_utf16();
    }
    text.len()
}

/// Changes the New workspace screen, by the rules of its pickers.
fn set_up(state: &mut State, target: &str, command: PluginComposerCommand) -> Result<(), String> {
    use PluginComposerCommand as Command;
    let (key, _) = new_workspace(state)
        .filter(|(_, shown)| shown == target)
        .ok_or(SCREEN_MOVED)?;
    if state.compose.creating.contains_key(&key) {
        return Err(SCREEN_LOCKED.into());
    }
    let form = form(state, &key).ok_or(SCREEN_MOVED)?;
    let (is_git, no_project) = (form.project.is_git, form.project.id.is_empty());
    match command {
        Command::SetIsolation { isolation } => {
            let isolation = match isolation.as_str() {
                "worktree" if !is_git => {
                    return Err("This project cannot create worktrees.".into());
                }
                "worktree" => WorkspaceIsolation::Worktree,
                _ => WorkspaceIsolation::Directory,
            };
            composer::choose_workspace_isolation(state, &key, isolation);
        }
        Command::SetBaseRef { name } => {
            if no_project {
                return Err("Choose a project first.".into());
            }
            let name = name.trim();
            if name.is_empty() {
                return Err("A base branch needs a name.".into());
            }
            composer::clear_workspace_pr(state, &key);
            // A new worktree branches off its base.
            state
                .compose
                .branches
                .entry(key.clone())
                .or_default()
                .checkout = false;
            if let Some(form) = composer::workspace_form_mut(state, &key) {
                form.worktree.selected_ref = Some(name.to_owned());
                form.worktree.checkout = false;
            }
        }
        Command::SetBranch { name } => {
            let name = name.as_deref().map(str::trim);
            if name == Some("") {
                return Err("A branch needs a name.".into());
            }
            let name = name.unwrap_or_default();
            let inputs = state.compose.branches.entry(key.clone()).or_default();
            inputs.name.replace_text(name);
            if is_git {
                composer::query_branches(state, &key, true);
            }
            if let Some(form) = composer::workspace_form_mut(state, &key) {
                form.worktree.branch_name = name.to_owned();
            }
        }
        Command::SetWorkspaceMetadata { patch } => {
            plugin::supports_metadata(state)?;
            if let Some(form) = composer::workspace_form_mut(state, &key) {
                composer::patch_map(&mut form.metadata, &patch);
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
#[path = "plugin_composers_tests.rs"]
mod tests;
