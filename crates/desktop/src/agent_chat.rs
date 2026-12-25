//! `AgentChat`: an agent's conversation that a plugin draws in its own surface (upstream
//! `agent-embed`), with the agent tab's timeline and composer and none of the tab's chrome.
//!
//! A chat acts as a split pane does. Its id takes the place of a pane's in element keys, and the
//! chat the user last pressed owns the composer while its surface is the one in front.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};

use rune::{El, Tx, col, row, text};
use serde_json::Value;

use crate::i18n::tr;
use crate::internal_link::{AgentLink, history_target, load_archived};
use crate::remote_agent_view;
use crate::state::{ActiveTab, AgentSession, ComposerDraftKey, Page, PeerLookup, State};
use crate::theme::{Theme, type_scale};
use crate::view::{Chrome, composer, session};

/// Set in the ids of chats. Workspace panes count up from zero.
const CHAT: u64 = 1 << 63;

pub(crate) fn is_chat(id: u64) -> bool {
    id & CHAT != 0
}

/// The surface around a chat.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Place {
    /// The tab of a workspace pane, whose id is known while the workspace is split.
    Tab(Option<u64>),
    /// A plugin's own page.
    Screen,
    /// Beside the workspace, such as an explorer tab.
    #[default]
    Aside,
}

/// The composer of a chat.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ChatComposer {
    /// A text box and Send: everything typed goes to the agent as written.
    pub plain: bool,
    pub placeholder: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Chat {
    owner: ComposerDraftKey,
    place: Place,
    composer: Option<ChatComposer>,
}

/// What the user looked at when they pressed a chat. It owns the keys only there: a tab opened
/// since has a composer of its own.
#[derive(Debug, PartialEq)]
struct Front {
    page: Page,
    workspace: String,
    pane: u64,
    tab: ActiveTab,
}

impl Front {
    fn of(state: &State) -> Self {
        Self {
            page: state.page.clone(),
            workspace: state.selected_workspace.clone(),
            pane: focused_pane(state),
            tab: state.active_tab.clone(),
        }
    }

    fn is_shown(&self, state: &State) -> bool {
        self.page == state.page
            && self.workspace == state.selected_workspace
            && self.pane == focused_pane(state)
            && self.tab == state.active_tab
    }
}

/// A workspace without a layout yet gets one whose only pane is the first.
fn focused_pane(state: &State) -> u64 {
    let layout = state.selected_workspace_layout();
    layout.map_or(0, |layout| layout.focused_pane_id)
}

/// The chats on the screen.
#[derive(Default)]
pub(crate) struct AgentChats {
    /// What the last frame drew, and what the current one has drawn so far.
    shown: RefCell<BTreeMap<u64, Chat>>,
    drawing: RefCell<BTreeMap<u64, Chat>>,
    /// Set while the shell is being drawn, but not inside a chat: rows built later and a chat in
    /// its own timeline draw none.
    chrome: Cell<Option<Chrome>>,
    pub place: Cell<Place>,
    /// The chats' menus.
    layer: RefCell<Vec<El>>,
    /// The chat the user last pressed.
    focus: Option<(u64, Front)>,
    /// The chats whose timelines are subscribed to.
    synced: BTreeMap<u64, Chat>,
    /// The agents of the chats that no workspace lists, which may be archived: in the last frame,
    /// in the current one so far, and those looked up.
    unlisted: RefCell<BTreeSet<String>>,
    drawing_unlisted: RefCell<BTreeSet<String>>,
    looked_up: BTreeSet<String>,
}

impl AgentChats {
    pub fn begin(&self, chrome: Chrome) {
        self.drawing.borrow_mut().clear();
        self.drawing_unlisted.borrow_mut().clear();
        self.place.set(Place::Aside);
        self.chrome.set(Some(chrome));
    }

    /// The menus the frame's chats opened.
    pub fn end(&self) -> Vec<El> {
        self.chrome.set(None);
        self.shown.replace(self.drawing.take());
        self.unlisted.replace(self.drawing_unlisted.take());
        self.layer.take()
    }

    pub fn contains(&self, id: u64) -> bool {
        self.shown.borrow().contains_key(&id)
    }

    /// Whether the last frame drew something else than what is subscribed to.
    pub fn changed(&self) -> bool {
        *self.shown.borrow() != self.synced
    }

    /// The displayed host's agents whose conversations are on the screen.
    pub fn agents(&self) -> BTreeSet<String> {
        let shown = self.shown.borrow();
        let own = shown.values().filter(|chat| !chat.owner.is_remote());
        own.map(|chat| chat.owner.agent_id.clone()).collect()
    }

    /// The other hosts' agents whose conversations are on the screen, by host and id.
    pub fn remote_agents(&self) -> BTreeSet<(String, String)> {
        let shown = self.shown.borrow();
        let owners = shown.values().map(|chat| &chat.owner);
        owners
            .filter_map(|owner| Some((owner.server_id.clone()?, owner.agent_id.clone())))
            .collect()
    }

    pub fn composer(&self, owner: &ComposerDraftKey) -> Option<ChatComposer> {
        self.shown.borrow().get(&owner.chat?)?.composer.clone()
    }

    /// Whether `owner` is a chat's composer that is only a text box and Send.
    pub fn plain(&self, owner: &ComposerDraftKey) -> bool {
        self.composer(owner).is_some_and(|composer| composer.plain)
    }
}

impl State {
    /// The composer of the chat that owns the keys.
    pub(crate) fn chat_composer_key(&self) -> Option<ComposerDraftKey> {
        let (id, front) = self.chats.focus.as_ref()?;
        let shown = self.chats.shown.borrow();
        let chat = shown.get(id).filter(|chat| chat.composer.is_some())?;
        (front.is_shown(self) && self.chat_in_front(chat)).then(|| chat.owner.clone())
    }

    fn chat_in_front(&self, chat: &Chat) -> bool {
        match chat.place {
            Place::Tab(Some(pane)) => focused_pane(self) == pane,
            Place::Tab(None) | Place::Screen | Place::Aside => true,
        }
    }

    /// The displayed host's agent of the active composer: the chat's that owns the keys, or the
    /// selected one.
    pub(crate) fn composer_agent(&self) -> Option<&AgentSession> {
        match self.chat_composer_key() {
            Some(key) if key.is_remote() => None,
            Some(key) => self.agent_by_id(&key.agent_id),
            None => self.selected_agent(),
        }
    }

    /// The first chat of the page or tab in front, for the focus shortcut before the user has
    /// pressed one.
    pub(crate) fn front_chat(&self) -> Option<u64> {
        let shown = self.chats.shown.borrow();
        let mut front = shown.iter().filter(|(_, chat)| {
            chat.composer.is_some() && chat.place != Place::Aside && self.chat_in_front(chat)
        });
        front.next().map(|(id, _)| *id)
    }

    /// The agents of the chats in front that have a composer.
    pub(crate) fn front_chat_agents(&self) -> BTreeSet<ComposerDraftKey> {
        let shown = self.chats.shown.borrow();
        let front = shown
            .values()
            .filter(|chat| chat.composer.is_some() && self.chat_in_front(chat));
        front.map(|chat| chat.owner.of_agent()).collect()
    }

    /// Gives the keys to chat `id`, or takes them from the other chats if it has no composer;
    /// returns whether it was not the one in use.
    pub(crate) fn focus_chat(&mut self, id: u64) -> bool {
        let chat = self.chats.shown.borrow().get(&id).cloned();
        let Some(chat) = chat else {
            return false;
        };
        if let Place::Tab(Some(pane)) = chat.place {
            self.focus_pane(pane);
        }
        if chat.composer.is_some() {
            // The view of another host's agent owns the composer as long as it is open.
            self.close_remote_agent();
        }
        let focus = Some((id, Front::of(self)));
        if self.chats.focus == focus {
            return false;
        }
        self.chats.focus = focus;
        self.sync_composer_owner();
        true
    }

    /// Gives the keys back to the workspace's own composer.
    pub(crate) fn release_chat(&mut self) {
        if self.chats.focus.take().is_some() {
            self.sync_composer_owner();
        }
    }

    /// Follows the chats that came and went with the last frame.
    pub(crate) fn sync_chats(&mut self) -> bool {
        let archived = self.sync_archived_chats();
        if !self.chats.changed() {
            return archived;
        }
        self.chats.synced = self.chats.shown.borrow().clone();
        self.chats.focus = self
            .chats
            .focus
            .take()
            .filter(|(id, _)| self.chats.synced.contains_key(id));
        self.sync_remote_chats();
        self.sync_composer_owner();
        true
    }

    /// Reads the archived agents of the chats, and forgets those that no chat or tab shows.
    fn sync_archived_chats(&mut self) -> bool {
        let unlisted = self.chats.unlisted.borrow().clone();
        let looked_up = std::mem::take(&mut self.chats.looked_up);
        for id in looked_up.difference(&unlisted) {
            if !crate::internal_link::has_archived_tab(self, id) {
                self.history_controls.archived_reads.remove(id);
                self.history_controls.archived_tabs.remove(id);
            }
        }
        let mut changed = false;
        for id in &unlisted {
            if self.history_controls.archived_tabs.contains_key(id) {
                continue;
            }
            let Some(link) = self.own_agent_link(id) else {
                continue;
            };
            if !looked_up.contains(id) {
                // It may have been archived since something else asked for it.
                let key = (link.server_id.clone(), link.agent_id.clone());
                let mut peers = self.peer_senders.borrow_mut();
                if !matches!(peers.get(&key), Some(PeerLookup::Pending)) {
                    peers.remove(&key);
                }
            }
            if let PeerLookup::Resolved(Some(row)) = history_target(self, &link)
                && row.archived
            {
                load_archived(self, &row);
                changed = true;
            }
        }
        self.chats.looked_up = unlisted;
        changed
    }

    /// An agent of the displayed host, once it is known which agents it lists.
    fn own_agent_link(&self, agent_id: &str) -> Option<AgentLink> {
        let ready = self.directory_loaded && self.saved_directory.is_none() && self.is_connected();
        let server_id = crate::state::displayed_host(self).filter(|_| ready)?;
        (!agent_id.is_empty()).then(|| AgentLink {
            server_id: server_id.to_owned(),
            agent_id: agent_id.to_owned(),
        })
    }
}

/// The chat a plugin's `AgentChat` with these props shows at `path` of its panel.
pub(crate) fn element(
    state: Option<&State>,
    props: &BTreeMap<String, Value>,
    panel: (&str, &str),
    path: &str,
    t: &Theme,
) -> El {
    let Some((state, chrome)) = state.and_then(|state| Some((state, state.chats.chrome.take()?)))
    else {
        return col();
    };
    let chat = chat(state, chrome, props, panel, path, t);
    state.chats.chrome.set(Some(chrome));
    chat
}

fn chat(
    state: &State,
    chrome: Chrome,
    props: &BTreeMap<String, Value>,
    panel: (&str, &str),
    path: &str,
    t: &Theme,
) -> El {
    let string = |name: &str| props.get(name).and_then(Value::as_str);
    let agent_id = string("agentId").unwrap_or_default();
    let host = string("hostId").filter(|host| {
        !host.is_empty() && !agent_id.is_empty() && *host != crate::state::displayed_host_id(state)
    });
    let place = state.chats.place.get();
    // The chat stays the same one as its tab moves to another pane.
    let steady = match place {
        Place::Tab(pane) => path.strip_prefix(&*crate::view::pane_key(pane, "")),
        Place::Screen | Place::Aside => None,
    };
    let mut hasher = DefaultHasher::new();
    let tab = matches!(place, Place::Tab(_));
    (panel, steady.unwrap_or(path), tab, host, agent_id).hash(&mut hasher);
    let id = hasher.finish() | CHAT;
    let composer = props.get("composer").map(|composer| ChatComposer {
        plain: composer.get("controls").and_then(Value::as_str) == Some("none"),
        placeholder: composer
            .get("placeholder")
            .and_then(Value::as_str)
            .map(str::to_owned),
    });
    let has_composer = composer.is_some();
    let draw = |mut owner: ComposerDraftKey| {
        owner.chat = Some(id);
        let chat = Chat {
            owner: owner.clone(),
            place,
            composer,
        };
        state.chats.drawing.borrow_mut().insert(id, chat);
        owner
    };
    if let Some(host) = host {
        let owner = draw(ComposerDraftKey::remote(host, agent_id));
        return remote_chat(state, chrome, owner, id, has_composer, t);
    }
    let found = state.workspaces.iter().find_map(|workspace| {
        let agent = workspace.agents.iter().find(|agent| agent.id == agent_id)?;
        Some((workspace, agent))
    });
    let Some((workspace, agent)) = found else {
        let mut unlisted = state.chats.drawing_unlisted.borrow_mut();
        unlisted.insert(agent_id.to_owned());
        return unlisted_chat(state, chrome, agent_id, id, t);
    };
    let owner = draw(ComposerDraftKey::new(&workspace.id, &agent.id));
    let active = state.chat_composer_key().as_ref() == Some(&owner);
    let mut layer = state.chats.layer.take();
    let content = session::session_content(
        state,
        agent,
        t,
        chrome,
        &mut layer,
        session::SessionAccess::Chat {
            owner: &owner,
            composer: has_composer.then_some(active),
        },
        Some(id),
    );
    state.chats.layer.replace(layer);
    surface(state, content, owner, id)
}

/// The conversation with an agent of another host, which is read once it is on the screen.
fn remote_chat(
    state: &State,
    chrome: Chrome,
    owner: ComposerDraftKey,
    id: u64,
    has_composer: bool,
    t: &Theme,
) -> El {
    let Some(view) = state.remote_view_of(&owner) else {
        return unavailable(tr(state.settings.lang(), "読み込み中…"), t);
    };
    let key = |name: &str| crate::view::pane_key(Some(id), name);
    let active = state.chat_composer_key().as_ref() == Some(&owner);
    let mut layer = state.chats.layer.take();
    let composer = has_composer.then(|| {
        if active {
            composer::composer(state, t, chrome, &mut layer, Some(id))
        } else {
            composer::inactive_composer(state, &owner, Some(id), t, chrome, &mut layer)
        }
    });
    let prefix = format!("pane-{id}");
    let mut content = col().w_full().grow(1.0).shrink().min_h(0.0).items_center();
    if !has_composer && let Some(facts) = state.remote_facts_line(view) {
        content.push_child(session::pane_subtitle(key("agent-pane-subtitle"), facts, t));
    }
    content.push_child(remote_agent_view::conversation(
        state,
        view,
        t,
        chrome,
        &mut layer,
        &prefix,
        Some(id),
        composer,
    ));
    state.chats.layer.replace(layer);
    if !has_composer {
        let (host, key) = (Some(&*view.server_id), key("parent-agent-callout"));
        let callout = crate::view::parent_callout(state, &view.session, host, key, t);
        let place = |callout| {
            col()
                .w_full()
                .px(16.0)
                .pb(16.0)
                .items_center()
                .child(callout)
        };
        content = content.children(callout.map(place));
    }
    if has_composer && !state.chats.plain(&owner) {
        content = if active {
            composer::file_drop_zone(content, state, t)
        } else {
            composer::file_drop_zone_for_owner(content, state, owner.clone(), Some(id), t)
        };
    }
    surface(state, content, owner, id)
}

/// Gives the chat the keys when it is pressed or the keyboard enters it.
fn surface(state: &State, content: El, owner: ComposerDraftKey, id: u64) -> El {
    let input_key = state.composer_input_key(&owner);
    col()
        .w_full()
        .items_center()
        .child(content)
        .on_any_press(move |state: &mut State, _, p, _| {
            let inside = (0.0..p.w).contains(&p.x) && (0.0..p.h).contains(&p.y);
            // A button of the toolbar gives the chat the keys on its click.
            if inside && state.compose.pane_toolbar_press.take() != Some(id) {
                state.focus_chat(id);
            }
        })
        .on_focus_within_change(move |state: &mut State, within, tx: &mut Tx| {
            // A split draws the chat anew with the keyboard still in it, and must not lose the
            // front to it. Its next key gives it the front anyway.
            let owned = matches!(&state.chats.focus, Some((focus, _)) if *focus == id);
            if within && !owned && tx.focus_within(&input_key) {
                state.focus_composer_owner(&owner);
            }
        })
}

/// The chat of an agent that no workspace lists: an archived one, or none at all.
fn unlisted_chat(state: &State, chrome: Chrome, agent_id: &str, id: u64, t: &Theme) -> El {
    let lang = state.settings.lang();
    let Some(tab) = state.history_controls.archived_tabs.get(agent_id) else {
        let lookup = state.own_agent_link(agent_id).map(|link| {
            let peers = state.peer_senders.borrow();
            peers.get(&(link.server_id, link.agent_id)).cloned()
        });
        let found = matches!(lookup, Some(Some(PeerLookup::Resolved(Some(_)))));
        let asking = matches!(lookup, Some(None | Some(PeerLookup::Pending)));
        let loading = state.live_mode && !state.directory_loaded;
        let message = if found || asking || loading {
            "読み込み中…"
        } else {
            "エージェントが見つかりません"
        };
        return unavailable(tr(lang, message), t);
    };
    let mut layer = state.chats.layer.take();
    let content = session::session_content(
        state,
        &tab.session,
        t,
        chrome,
        &mut layer,
        session::SessionAccess::ReadOnly,
        Some(id),
    );
    state.chats.layer.replace(layer);
    let reopening = state.history_controls.reopening.as_ref();
    let restoring = reopening.is_some_and(|open| open.agent_id == agent_id);
    let label = if restoring {
        tr(lang, "アーカイブを解除中")
    } else {
        tr(lang, "アーカイブを解除")
    };
    let agent = agent_id.to_owned();
    let unarchive = crate::view::action_button(
        crate::view::pane_key(Some(id), "archived-agent-unarchive"),
        label,
        label,
        !restoring && state.is_connected(),
        t.surface2,
        t.foreground,
        move |state: &mut State, _| {
            let Some(link) = state.own_agent_link(&agent) else {
                return;
            };
            if let PeerLookup::Resolved(Some(row)) = history_target(state, &link) {
                crate::sidebar_actions::unarchive_in_place(state, &row);
            }
        },
    );
    col().w_full().items_center().child(content).child(
        row()
            .key(crate::view::pane_key(Some(id), "archived-agent-indicator"))
            .center_y()
            .gap(12.0)
            .py(12.0)
            .child(
                text(tr(lang, "このエージェントはアーカイブされています"))
                    .font(type_scale::base())
                    .color(t.foreground_muted),
            )
            .child(unarchive),
    )
}

fn unavailable(message: &'static str, t: &Theme) -> El {
    col().w_full().center().gap(12.0).child(
        text(message)
            .font(type_scale::base())
            .color(t.foreground_muted),
    )
}

#[cfg(test)]
#[path = "agent_chat_tests.rs"]
mod tests;
