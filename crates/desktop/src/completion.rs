//! One active search per editor, with provider command lists retained for this connection.
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use paseo_client::new_request_id;
use paseo_protocol::{
    AgentSlashCommand, DirectorySuggestionEntry, DirectorySuggestionKind,
    DirectorySuggestionsRequest, ListCommandsRequest, ProviderDraftConfig,
};
use rune::{Key, KeyEvent, Tx};

use crate::autocomplete::{self, Kind, Token};
use crate::bridge::BridgeCommand;
use crate::composer::controls_view;
use crate::state::{ComposerDraftKey, State};

#[derive(PartialEq)]
struct Search {
    lang: crate::i18n::Lang,
    owner: ComposerDraftKey,
    cwd: String,
    draft: Option<ProviderDraftConfig>,
    token: Token,
}

fn search(state: &State) -> Option<Search> {
    if state.compose.fullscreen {
        return None;
    }
    let edit = &state.composer;
    if state.recalled_prompt.is_some() || edit.anchor != edit.focus || edit.preedit().is_some() {
        return None;
    }
    let token = autocomplete::token(&edit.text, edit.focus)?;
    let owner = state.selected_composer_key()?;
    if state.chats.plain(&owner) {
        return None;
    }
    if owner.is_remote() {
        let remote = state.remote_view_of(&owner)?;
        let cwd = remote.session.config.cwd.clone();
        if cwd.trim().is_empty() {
            return None;
        }
        return Some(Search {
            lang: state.settings.lang(),
            owner,
            cwd,
            draft: None,
            token,
        });
    }
    let config = state.compose.drafts.get(&owner);
    let fork = config.and_then(|c| c.fork.as_deref());
    let cwd = fork
        .map(|f| &f.cwd)
        .or_else(|| {
            state
                .composer_agent()
                .filter(|_| !owner.is_draft())
                .map(|a| &a.config.cwd)
        })
        .filter(|path| !path.trim().is_empty())
        .or_else(|| Some(&state.selected_workspace()?.path))?
        .clone();
    let draft = if owner.is_draft() && token.kind == Kind::Command {
        let view = controls_view(state)?;
        let mut options = fork.map(|f| f.options.clone()).unwrap_or_default();
        if let Some(config) = config {
            for (key, value) in &config.options {
                options.insert(key.clone(), (*value).into());
            }
        }
        Some(ProviderDraftConfig {
            provider: view.provider,
            cwd: cwd.clone(),
            model: view.model_id,
            mode_id: view.mode_id,
            thinking_option_id: view.thinking_id,
            feature_values: None,
            provider_options: (!options.is_empty()).then_some(options),
        })
    } else {
        None
    };
    Some(Search {
        lang: state.settings.lang(),
        owner,
        cwd,
        draft,
        token,
    })
}

#[derive(Clone, Copy)]
pub(crate) enum ClientCommand {
    Exit,
    Clear,
}

const CLIENT_COMMANDS: &[(&str, ClientCommand)] = &[
    ("exit", ClientCommand::Exit),
    ("quit", ClientCommand::Exit),
    ("q", ClientCommand::Exit),
    ("clear", ClientCommand::Clear),
    ("new", ClientCommand::Clear),
];

pub(crate) fn client_command(name: &str) -> Option<ClientCommand> {
    CLIENT_COMMANDS
        .iter()
        .find_map(|&(n, command)| (name == n).then_some(command))
}

/// The commands plugins add to the composer `owner` names, in the order they are found: a name
/// taken twice runs the first (upstream `usePluginClientSlashCommands`).
fn plugin_commands<'a>(
    state: &'a State,
    owner: &ComposerDraftKey,
) -> impl Iterator<Item = (&'a str, &'a paseo_plugin_ui::SlashCommandContribution)> {
    let new_workspace = state
        .compose
        .drafts
        .get(owner)
        .and_then(|draft| draft.fork.as_ref())
        .is_some_and(|fork| fork.new_workspace.is_some());
    let draft = owner.is_draft();
    let server = owner
        .server_id
        .as_deref()
        .or(crate::state::displayed_host(state));
    let plugins = state.plugins_on(server.unwrap_or_default());
    let plugins = plugins.filter(move |_| !new_workspace);
    plugins.flat_map(move |plugin| {
        let commands = plugin.composer.slash_commands.iter();
        commands
            .filter(move |command| !draft || command.context != "agent")
            .map(|command| (plugin.plugin_id.as_str(), command))
    })
}

/// Runs `text` when it is the `/command` of a plugin; false sends it to the agent.
pub(crate) fn run_plugin_command(state: &mut State, owner: &ComposerDraftKey, text: &str) -> bool {
    let Some(text) = text.trim().strip_prefix('/') else {
        return false;
    };
    let (name, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let plugin = plugin_commands(state, owner)
        .find(|(_, command)| command.name == name)
        .map(|(plugin_id, _)| plugin_id.to_owned());
    let Some(plugin_id) = plugin else {
        return false;
    };
    let command = BridgeCommand::RunPluginSlashCommand {
        plugin_id,
        name: name.to_owned(),
        args: args.trim().to_owned(),
        target: paseo_plugin_ui::CommandTarget {
            workspace_id: match state.remote_view_of(owner) {
                Some(view) => view.workspace_id.clone(),
                None => Some(owner.workspace_id.clone()),
            },
            agent_id: (!owner.is_draft()).then(|| owner.agent_id.clone()),
        },
    };
    let attachments = state.compose.attachments.get(owner);
    if attachments.is_some_and(|list| !list.is_empty()) {
        let lang = state.settings.lang();
        state.visible_error = Some(crate::state::VisibleError {
            title: crate::i18n::tr(lang, "コマンドを実行できませんでした").to_owned(),
            message: crate::i18n::trf(
                lang,
                "/{0} を実行するには添付ファイルを削除してください。",
                &[name],
            ),
        });
        return true;
    }
    if !send(state, command) {
        return false;
    }
    crate::composer::command_taken(state, owner);
    true
}

pub(crate) enum Row {
    File(DirectorySuggestionEntry),
    Command(AgentSlashCommand, Source),
}

/// Who runs a command.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Agent,
    App,
    /// By its name.
    Plugin(String),
}

pub(crate) struct Popup {
    pub rows: Vec<Row>,
    pub selected: usize,
    pub loading: bool,
    pub files: bool,
}

impl Popup {
    fn fill(&mut self, rows: impl DoubleEndedIterator<Item = Row>) {
        self.rows = rows.rev().collect();
        self.selected = self.rows.len().saturating_sub(1);
        self.loading = false;
    }
}

struct Active {
    search: Search,
    /// The plugins' commands that the rows were made with.
    plugins: Vec<(String, AgentSlashCommand)>,
    popup: Popup,
    pending: Option<String>,
    deadline: Option<Instant>,
    visible: bool,
}

struct Cached {
    cwd: String,
    draft: Option<ProviderDraftConfig>,
    commands: Vec<AgentSlashCommand>,
}

#[derive(Default)]
pub(crate) struct Store {
    active: Option<Active>,
    dismissed: Option<Search>,
    cache: BTreeMap<ComposerDraftKey, Cached>,
}

impl Store {
    pub fn close(&mut self) {
        self.active = None;
        self.dismissed = None;
    }
}

pub(crate) fn popup(state: &State) -> Option<&Popup> {
    let active = state.compose.completion.active.as_ref()?;
    (active.visible && search(state).as_ref() == Some(&active.search)).then_some(&active.popup)
}

fn plugin_rows(state: &State, search: &Search) -> Vec<(String, AgentSlashCommand)> {
    if search.token.kind != Kind::Command || search.token.start != 0 {
        return Vec::new();
    }
    let mut rows: Vec<(String, AgentSlashCommand)> = Vec::new();
    for (plugin_id, command) in plugin_commands(state, &search.owner) {
        let mut names = rows.iter().map(|(_, row)| &row.name);
        if client_command(&command.name).is_none() && names.all(|name| *name != command.name) {
            let name = crate::command_center::plugin_name(state, plugin_id);
            let row = AgentSlashCommand {
                name: command.name.clone(),
                description: command.description.clone(),
                argument_hint: command.argument_hint.clone(),
                kind: None,
            };
            rows.push((name.to_owned(), row));
        }
    }
    rows
}

fn filter(
    active: &mut Active,
    plugins: Vec<(String, AgentSlashCommand)>,
    commands: &[AgentSlashCommand],
) {
    active.plugins = plugins;
    let (query, plugins) = (&active.search, &active.plugins);
    let plugin = |name: &str| plugins.iter().find(|(_, command)| command.name == name);
    let merged;
    let commands = if query.token.start == 0 {
        let mut root = Vec::new();
        if !query.owner.is_draft() && !query.owner.is_remote() {
            for &(name, command) in CLIENT_COMMANDS {
                let description = match command {
                    ClientCommand::Exit => "現在のエージェントをアーカイブ",
                    ClientCommand::Clear => "このエージェントをアーカイブして新しい下書きを開始",
                };
                root.push(AgentSlashCommand {
                    name: name.into(),
                    description: crate::i18n::tr(query.lang, description).into(),
                    argument_hint: String::new(),
                    kind: None,
                });
            }
        }
        root.extend(plugins.iter().map(|(_, command)| command.clone()));
        // Upstream reserves names before hiding built-ins for drafts.
        root.extend(
            commands
                .iter()
                .filter(|c| client_command(&c.name).is_none() && plugin(&c.name).is_none())
                .cloned(),
        );
        merged = root;
        &merged[..]
    } else {
        commands
    };
    let matches = autocomplete::ranked_commands(commands, &query.token);
    active.popup.fill(matches.into_iter().map(|command| {
        let source = if let Some((name, _)) = plugin(&command.name) {
            Source::Plugin(name.clone())
        } else if query.token.start == 0 && client_command(&command.name).is_some() {
            Source::App
        } else {
            Source::Agent
        };
        Row::Command(command, source)
    }));
    active.visible = true;
    active.deadline = None;
}

fn send(state: &State, command: BridgeCommand) -> bool {
    state
        .bridge_commands
        .as_ref()
        .is_some_and(|tx| tx.send(command).is_ok())
}

pub(crate) fn refresh(state: &mut State, tx: &mut Tx) -> bool {
    let current = search(state);
    let store = &mut state.compose.completion;
    let Some(query) = current else {
        let changed = store.active.is_some();
        store.close();
        return changed;
    };
    if store.dismissed.as_ref() == Some(&query) {
        return false;
    }
    store.dismissed = None;
    if let Some(active) = &mut store.active {
        if active.search == query {
            return refresh_plugins(state, &query);
        }
        // list_commands has no filter on the wire. Keep one request while typing.
        if query.token.kind == Kind::Command
            && !active.popup.files
            && active.pending.is_some()
            && query.owner == active.search.owner
            && query.cwd == active.search.cwd
            && query.draft == active.search.draft
        {
            active.search = query;
            return true;
        }
    }
    let plugins = plugin_rows(state, &query);
    let store = &mut state.compose.completion;
    let files = query.token.kind == Kind::File;
    let delay = Duration::from_millis(if files { 180 } else { 300 });
    let mut active = Active {
        search: query,
        plugins: Vec::new(),
        popup: Popup {
            rows: vec![],
            selected: 0,
            loading: true,
            files,
        },
        pending: None,
        deadline: Some(Instant::now() + delay),
        visible: files,
    };
    let q = &active.search;
    if !files {
        if let Some(cached) = store
            .cache
            .get(&q.owner)
            .filter(|c| c.cwd == q.cwd && c.draft == q.draft)
        {
            filter(&mut active, plugins, &cached.commands);
        } else if state.live_mode {
            let request_id = new_request_id();
            let request = ListCommandsRequest {
                request_id: request_id.clone(),
                agent_id: q.owner.agent_id.clone(),
                draft_config: q.draft.clone(),
            };
            let command = if let Some(server_id) = &q.owner.server_id {
                BridgeCommand::ListRemoteCommands {
                    server_id: server_id.clone(),
                    request,
                }
            } else {
                BridgeCommand::ListCommands(request)
            };
            if send(state, command) {
                active.pending = Some(request_id);
            } else {
                filter(&mut active, plugins, &[]);
            }
        } else {
            filter(
                &mut active,
                plugins,
                &[AgentSlashCommand {
                    name: "compact".into(),
                    description: "Summarize this conversation".into(),
                    argument_hint: "[instructions]".into(),
                    kind: None,
                }],
            );
        }
    } else if !state.live_mode {
        active.popup.fill(sample_files(&q.token.query));
        active.deadline = None;
    }
    if active.deadline.is_some() {
        tx.wake_after(delay);
    }
    state.compose.completion.active = Some(active);
    true
}

/// A plugin that started or stopped changes the open list of commands.
fn refresh_plugins(state: &mut State, query: &Search) -> bool {
    let plugins = plugin_rows(state, query);
    let store = &mut state.compose.completion;
    let Some(active) = &mut store.active else {
        return false;
    };
    if active.popup.files || active.pending.is_some() || active.plugins == plugins {
        return false;
    }
    let row = active.popup.rows.get(active.popup.selected);
    let selected = match row {
        Some(Row::Command(command, _)) => Some(command.name.clone()),
        _ => None,
    };
    let cached = store.cache.get(&query.owner);
    let commands = cached.map_or(&[][..], |cached| &cached.commands);
    filter(active, plugins, commands);
    let mut rows = active.popup.rows.iter();
    let same = |row: &Row| matches!(row, Row::Command(c, _) if Some(&c.name) == selected.as_ref());
    if let Some(index) = rows.position(same) {
        active.popup.selected = index;
    }
    true
}

pub(crate) fn poll(state: &mut State, tx: &mut Tx) -> bool {
    let input_key = state
        .selected_composer_key()
        .map(|owner| state.composer_input_key(&owner));
    if !input_key
        .as_deref()
        .is_some_and(|input_key| tx.focus_within(input_key))
        || !state.is_connected()
    {
        let changed = state.compose.completion.active.is_some();
        state.compose.completion.close();
        return changed;
    }
    let changed = refresh(state, tx);
    tick(state, tx, Instant::now()) || changed
}

pub(crate) fn tick(state: &mut State, tx: &mut Tx, now: Instant) -> bool {
    let Some(active) = state.compose.completion.active.as_mut() else {
        return false;
    };
    let Some(deadline) = active.deadline else {
        return false;
    };
    if let Some(delay) = deadline.checked_duration_since(now) {
        tx.wake_after(delay);
        return false;
    }
    active.deadline = None;
    active.visible = true;
    if active.popup.files {
        let request_id = new_request_id();
        let request = DirectorySuggestionsRequest {
            request_id: request_id.clone(),
            cwd: Some(active.search.cwd.clone()),
            query: active.search.token.query.clone(),
            include_files: Some(true),
            include_directories: Some(true),
            limit: Some(50),
            match_mode: None,
        };
        active.pending = Some(request_id.clone());
        let command = if let Some(server_id) = &active.search.owner.server_id {
            BridgeCommand::RemoteDirectorySuggestions {
                server_id: server_id.clone(),
                request,
            }
        } else {
            BridgeCommand::DirectorySuggestions(request)
        };
        if !send(state, command) {
            files_loaded(state, &request_id, vec![]);
        }
    }
    true
}

fn response<'a>(state: &'a mut State, id: &str, files: bool) -> Option<&'a mut Active> {
    let current = search(state)?;
    let active = state.compose.completion.active.as_mut()?;
    if active.pending.as_deref() != Some(id)
        || active.popup.files != files
        || active.search != current
    {
        return None;
    }
    active.pending = None;
    Some(active)
}

pub(crate) fn files_loaded(state: &mut State, id: &str, entries: Vec<DirectorySuggestionEntry>) {
    if let Some(active) = response(state, id, true) {
        active.popup.fill(entries.into_iter().map(Row::File));
    }
}

pub(crate) fn commands_loaded(
    state: &mut State,
    id: &str,
    commands: Option<Vec<AgentSlashCommand>>,
) {
    let plugins = search(state).map_or_else(Vec::new, |search| plugin_rows(state, &search));
    let Some(active) = response(state, id, false) else {
        return;
    };
    let commands = commands.map(|mut commands| {
        let mut seen = std::collections::HashSet::new();
        commands.retain(|cmd| seen.insert(cmd.name.clone()));
        commands
    });
    filter(active, plugins, commands.as_deref().unwrap_or_default());
    if let Some(commands) = commands {
        let owner = active.search.owner.clone();
        let cached = Cached {
            cwd: active.search.cwd.clone(),
            draft: active.search.draft.clone(),
            commands,
        };
        state.compose.completion.cache.insert(owner, cached);
    }
}

pub(crate) fn accept(state: &mut State, index: usize, tx: &mut Tx) {
    let Some(row) = popup(state).and_then(|p| p.rows.get(index)) else {
        return;
    };
    let value = match row {
        Row::File(e) => &e.path,
        Row::Command(c, _) => &c.name,
    };
    let value = value.clone();
    let Some(query) = search(state) else { return };
    let (text, caret) = autocomplete::replace(&state.composer.text, &query.token, &value);
    if query.token.kind == Kind::Command
        && query.token.start == 0
        && text.trim().strip_prefix('/') == Some(value.as_str())
        && let Some(command) = client_command(&value)
        && crate::composer::run_client_command(state, &query.owner, command)
    {
        return;
    }
    state.composer.replace_text_recorded(text);
    state.composer.set_selection(caret, caret);
    state.compose.completion.close();
    state.composer_changed(tx);
    if let Some(owner) = state.selected_composer_key() {
        let input_key = state.composer_input_key(&owner);
        tx.focus(&input_key, false);
    }
}

pub(crate) fn key(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if event.mods != rune::Mods::default() {
        return false;
    }
    let current = search(state);
    let Some(active) = state.compose.completion.active.as_mut() else {
        return false;
    };
    if current.as_ref() != Some(&active.search) {
        return false;
    }
    let count = active.popup.rows.len();
    let index = active.popup.selected;
    match event.key {
        Key::Escape => {
            state.compose.completion.dismissed =
                state.compose.completion.active.take().map(|a| a.search);
        }
        Key::Up | Key::Down if count > 0 => {
            let next = if event.key == Key::Up {
                (index + count - 1) % count
            } else {
                (index + 1) % count
            };
            active.popup.selected = next;
            let key = state.composer_key(&format!("composer-autocomplete-{next}"));
            tx.scroll_into_view(key);
        }
        Key::Enter | Key::Tab if count > 0 => accept(state, index, tx),
        _ => return false,
    }
    true
}

fn sample_files(query: &str) -> impl DoubleEndedIterator<Item = Row> + '_ {
    [
        "src",
        "src/main.rs",
        "src/composer.rs",
        "src/view",
        "src/view/composer.rs",
    ]
    .into_iter()
    .filter(move |path| path.contains(query))
    .map(|path| {
        Row::File(DirectorySuggestionEntry {
            path: path.into(),
            kind: if path.ends_with(".rs") {
                DirectorySuggestionKind::File
            } else {
                DirectorySuggestionKind::Directory
            },
        })
    })
}

pub(crate) fn mock_files(state: &mut State) {
    state.composer.replace_text("@src");
    refresh(state, &mut Tx::default());
}
