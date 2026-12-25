//! Detail view for an agent on another connected host (upstream's
//! `/h/{serverId}/agent/{agentId}` route). It shows the fetched timeline with the ordinary
//! composer for that host, permission cards and rewinds; Back returns to the previous workspace
//! view.

use rune::{El, col, row, spacer, text};

use crate::i18n::{Lang, tr, trf};
use crate::state::{RemoteAgentView, State};
use crate::theme::{Theme, metrics, type_scale};
use crate::view::{Chrome, action_button, content_width, icon_button, session};

pub(crate) fn panel(
    state: &State,
    view: &RemoteAgentView,
    t: &Theme,
    chrome: Chrome,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let title = if view.session.title.trim().is_empty() {
        view.agent_id.clone()
    } else {
        view.session.title.clone()
    };
    let sidebar_visible = state.sidebar_visible();
    let mut header = row()
        .key("remote-agent-header")
        .role("toolbar")
        .label(title.clone())
        .w_full()
        .h(metrics::HEADER_HEIGHT)
        .pl(if sidebar_visible {
            12.0
        } else {
            chrome.content_start()
        })
        .pr(chrome.content_end(12.0))
        .gap(8.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .window_drag();
    header.push_child(
        icon_button(
            "remote-agent-back",
            &crate::icons::ARROW_LEFT,
            tr(lang, "戻る"),
            metrics::HEADER_BUTTON,
            metrics::ICON_MD,
            t.foreground,
            t,
        )
        .on_press(State::close_remote_agent),
    );
    header.push_child(crate::plugin_icons::agent_provider_glyph(
        &view.session.provider,
        Some(&view.server_id),
        16.0,
        t.foreground_muted,
    ));
    header.push_child(
        col()
            .shrink()
            .min_w(0.0)
            .child(
                text(title.clone())
                    .key("remote-agent-title")
                    .font(type_scale::base_medium())
                    .color(t.foreground)
                    .truncate()
                    .help(title.clone()),
            )
            .child(
                row().gap(6.0).center_y().child(
                    text(trf(lang, "{0} のエージェント", &[view.host_label.as_str()]))
                        .key("remote-agent-host")
                        .font(type_scale::meta())
                        .color(t.foreground_muted)
                        .truncate(),
                ),
            ),
    );
    header.push_child(spacer());
    header.push_child(
        icon_button(
            "remote-agent-close",
            &crate::icons::X,
            tr(lang, "閉じる"),
            metrics::HEADER_BUTTON,
            metrics::ICON_MD,
            t.foreground_muted,
            t,
        )
        .on_press(State::close_remote_agent),
    );
    let composer = crate::view::composer::composer(state, t, chrome, layer, None);
    let key_prefix = "remote-agent";
    let body = conversation(
        state,
        view,
        t,
        chrome,
        layer,
        key_prefix,
        None,
        Some(composer),
    );
    let pane = col()
        .key("remote-agent-view")
        .role("region")
        .label(title)
        .w_full()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h_full()
        .fill(t.surface0)
        .child(header)
        .child(body)
        .on_escape(|state: &mut State, _| state.close_remote_agent());
    crate::view::composer::file_drop_zone(pane, state, t)
}

/// The conversation with an agent of another host, for its view or a plugin's chat, whose id is
/// `pane`. The keys of its elements begin with `prefix`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn conversation(
    state: &State,
    view: &RemoteAgentView,
    t: &Theme,
    chrome: Chrome,
    layer: &mut Vec<El>,
    prefix: &str,
    pane: Option<u64>,
    composer: Option<El>,
) -> El {
    let lang = state.settings.lang();
    let key = |name: &str| format!("{prefix}-{name}");
    let mut body = col()
        .key(key("body"))
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .items_center();
    if let Some(error) = &view.error {
        body.push_child(remote_error(lang, view, error, prefix, t));
    }
    let mut content = col()
        .key(key("content"))
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .items_center();
    if view.loading && view.session.timeline.is_empty() {
        content.push_child(col().key(key("loading")).grow(1.0).center().child(
            session::history_spinner(
                key("spinner"),
                tr(lang, "リモートエージェントを読み込み中"),
                t,
            ),
        ));
    } else {
        if view.has_older && view.start_cursor.is_some() {
            let loading_label = tr(lang, "読み込み中…");
            let load_label = tr(lang, "以前の項目を読み込む");
            let (server_id, agent_id) = view.key();
            content.push_child(row().w_full().center().pt(8.0).child(action_button(
                key("load-older"),
                if view.loading {
                    loading_label
                } else {
                    load_label
                },
                load_label,
                !view.loading,
                t.surface3,
                t.foreground,
                move |state: &mut State, _| state.load_older_remote_agent(&server_id, &agent_id),
            )));
        }
        if view.session.timeline.is_empty() {
            if !view.loading && view.error.is_none() {
                content.push_child(
                    text(tr(lang, "タイムラインに項目がありません"))
                        .key(key("empty"))
                        .mt(24.0)
                        .font(type_scale::base())
                        .color(t.foreground_muted),
                );
            }
            if let Some(cards) =
                session::remote_permission_cards(state, &view.server_id, &view.agent_id, t)
            {
                content.push_child(cards);
            }
            let footers = session::remote_chat_footers(state, view, key, t);
            content = content.children(footers);
        } else {
            content.push_child(session::session_content(
                state,
                &view.session,
                t,
                chrome,
                layer,
                session::SessionAccess::Remote {
                    key_prefix: prefix,
                    server_id: &view.server_id,
                },
                pane,
            ));
        }
    }
    body.push_child(content);
    let Some(composer) = composer else {
        return body;
    };
    let mut composer_column = col().w_full().items_center().gap(6.0);
    if let Some(error) = &view.send_error {
        composer_column.push_child(content_width(
            text(error.clone())
                .key(key("send-error"))
                .role("alert")
                .label(error.clone())
                .font(type_scale::sm())
                .color(t.status_danger)
                .wrap()
                .px(4.0),
        ));
    }
    composer_column.push_child(composer);
    body.child(
        col()
            .w_full()
            .px(16.0)
            .pb(16.0)
            .pt(8.0)
            .child(composer_column),
    )
}

fn remote_error(lang: Lang, view: &RemoteAgentView, message: &str, prefix: &str, t: &Theme) -> El {
    let (server_id, agent_id) = view.key();
    let retry = tr(lang, "再試行");
    content_width(
        col()
            .key(format!("{prefix}-error"))
            .role("alert")
            .label(message.to_owned())
            .w_full()
            .mt(12.0)
            .px(16.0)
            .py(12.0)
            .gap(8.0)
            .fill(t.surface1)
            .border(1.0, t.status_danger)
            .radius(16.0)
            .child(
                text(tr(lang, "リモートエージェントを読み込めませんでした"))
                    .font(type_scale::base_medium())
                    .color(t.foreground),
            )
            .child(
                text(message.to_owned())
                    .font(type_scale::base())
                    .color(t.foreground_muted)
                    .wrap(),
            )
            .child(row().child(action_button(
                format!("{prefix}-retry"),
                retry,
                retry,
                true,
                t.surface2,
                t.foreground,
                move |state: &mut State, _| state.retry_remote_agent(&server_id, &agent_id),
            ))),
    )
}

#[cfg(test)]
mod tests {
    use crate::bridge::{BridgeCommand, BridgeEvent};
    use crate::state::{AgentSession, ConnectionStatus, RemoteAgentView, State};
    use rune::{Env, Key, KeyEvent, Mods, Runtime};
    use std::sync::mpsc::{Receiver, Sender, channel};

    fn remote_state(loading: bool) -> (State, Receiver<BridgeCommand>, Sender<BridgeEvent>) {
        let (commands, received) = channel();
        let (events, events_rx) = channel();
        let mut state = State::default();
        state.live_mode = true;
        state.bridge_commands = Some(commands);
        state.bridge_events = Some(events_rx);
        state.connection = ConnectionStatus::Connected {
            endpoint: "test".into(),
        };
        state.remote_agent = Some(RemoteAgentView {
            server_id: "remote".into(),
            agent_id: "agent-review".into(),
            workspace_id: None,
            host_label: "Build".into(),
            request_id: 1,
            loading,
            pending_before: None,
            error: None,
            session: AgentSession::default(),
            start_cursor: None,
            has_older: false,
            loaded_older: false,
            retention: Default::default(),
            epoch: None,
            retirements: Default::default(),
            active_segment_start_seq: None,
            live: false,
            pending_permissions: Default::default(),
            supports_rewind: false,
            rewind_applies_live: false,
            sending: false,
            send_request_id: 0,
            send_error: None,
            controls_provider: None,
            controls_model: None,
            controls_loaded: None,
        });
        state.sync_composer_owner();
        (state, received, events)
    }

    fn runtime(state: State) -> Runtime<State> {
        Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0))
    }

    fn remote_key(agent_id: &str) -> crate::state::ComposerDraftKey {
        crate::state::ComposerDraftKey::remote("remote", agent_id)
    }

    fn remote_draft_text(state: &State, agent_id: &str) -> String {
        state.composer_text(&remote_key(agent_id)).to_owned()
    }

    fn set_remote_draft(state: &mut State, agent_id: &str, text: &str) {
        state.set_composer_text(&remote_key(agent_id), text.to_owned());
    }

    fn remote_sends(
        received: &Receiver<BridgeCommand>,
    ) -> Vec<(String, String, String, u64, String)> {
        received
            .try_iter()
            .filter_map(|command| match command {
                BridgeCommand::SendRemoteMessage {
                    server_id,
                    agent_id,
                    text,
                    request_id,
                    message_id,
                    ..
                } => Some((server_id, agent_id, text, request_id, message_id)),
                _ => None,
            })
            .collect()
    }

    fn poll(rt: &mut Runtime<State>) {
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        rt.frame(0.016);
    }

    #[test]
    fn remote_agent_composer_sends_by_enter_and_refreshes_on_success() {
        let (state, received, events) = remote_state(false);
        let mut rt = runtime(state);
        rt.frame(0.0);
        rt.update(|_, tx| tx.focus("remote-composer-remote", false));
        rt.frame(0.01);
        rt.key(KeyEvent::from(Key::Text("hello".into())));
        rt.frame(0.02);
        // Shift+Enter inserts a newline instead of sending.
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods {
                shift: true,
                ..Mods::default()
            },
        });
        rt.frame(0.03);
        rt.key(KeyEvent::from(Key::Text("world".into())));
        rt.frame(0.04);
        assert!(remote_sends(&received).is_empty());
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(0.05);
        let sends = remote_sends(&received);
        assert_eq!(sends.len(), 1, "{sends:?}");
        assert_eq!(sends[0].0, "remote");
        assert_eq!(sends[0].1, "agent-review");
        assert_eq!(sends[0].2, "hello\nworld");
        assert!(rt.state.remote_agent.as_ref().unwrap().sending);
        assert_eq!(rt.state.composer.text, "hello\nworld");
        // Enter while the send is in flight does not send twice.
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(0.06);
        assert!(remote_sends(&received).is_empty());
        events
            .send(BridgeEvent::RemoteMessageSent {
                server_id: "remote".into(),
                agent_id: "agent-review".into(),
                request_id: sends[0].3,
                result: Ok(()),
            })
            .unwrap();
        poll(&mut rt);
        let view = rt.state.remote_agent.as_ref().unwrap();
        assert!(!view.sending);
        assert!(view.send_error.is_none());
        assert!(rt.state.composer.text.is_empty());
        assert!(remote_draft_text(&rt.state, "agent-review").is_empty());
        let commands: Vec<_> = received.try_iter().collect();
        assert!(
            commands.iter().any(|command| matches!(
                command,
                BridgeCommand::FetchRemoteAgent {
                    server_id,
                    agent_id,
                    before: None,
                    ..
                } if server_id == "remote" && agent_id == "agent-review"
            )),
            "{commands:?}"
        );
    }

    #[test]
    fn remote_agent_composer_follows_mod_enter_shortcut() {
        let (mut state, received, _events) = remote_state(false);
        state.settings.send_shortcut = crate::preferences::SendShortcut::ModEnter;
        let mut rt = runtime(state);
        rt.frame(0.0);
        rt.update(|_, tx| tx.focus("remote-composer-remote", false));
        rt.frame(0.01);
        rt.key(KeyEvent::from(Key::Text("hello".into())));
        rt.frame(0.02);
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(0.03);
        assert!(remote_sends(&received).is_empty());
        assert_eq!(rt.state.composer.text, "hello\n");
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods {
                cmd: true,
                ..Mods::default()
            },
        });
        rt.frame(0.04);
        let sends = remote_sends(&received);
        assert_eq!(sends.len(), 1, "{sends:?}");
        assert_eq!(sends[0].2, "hello");
    }

    #[test]
    fn remote_agent_composer_drafts_survive_view_changes_and_clear_only_on_success() {
        let (mut state, received, _events) = remote_state(false);
        set_remote_draft(&mut state, "agent-review", "draft-review");

        // Switching to another remote agent starts empty and keeps the old draft.
        state.open_remote_agent("remote", "agent-other");
        assert!(remote_draft_text(&state, "agent-other").is_empty());
        set_remote_draft(&mut state, "agent-other", "draft-other");

        // Reopening the same remote agent (e.g. from its notification) restores its draft.
        state.open_remote_agent("remote", "agent-review");
        assert_eq!(remote_draft_text(&state, "agent-review"), "draft-review");
        assert_eq!(state.composer.text, "draft-review");
        state.open_remote_agent("remote", "agent-other");
        assert_eq!(remote_draft_text(&state, "agent-other"), "draft-other");

        // Leaving the remote view for a local agent keeps the draft too.
        state.close_remote_agent();
        state.open_remote_agent("remote", "agent-other");
        assert_eq!(remote_draft_text(&state, "agent-other"), "draft-other");

        // A failed send keeps the draft, even after leaving and returning.
        state.send_remote_message();
        let sends = remote_sends(&received);
        assert_eq!(sends.len(), 1, "{sends:?}");
        state.apply_remote_message_sent(
            "remote".into(),
            "agent-other".into(),
            sends[0].3,
            Err("offline".into()),
        );
        assert_eq!(remote_draft_text(&state, "agent-other"), "draft-other");
        state.open_remote_agent("remote", "agent-review");
        state.open_remote_agent("remote", "agent-other");
        assert_eq!(remote_draft_text(&state, "agent-other"), "draft-other");

        // A successful send clears only the sent agent's draft.
        state.send_remote_message();
        let sends = remote_sends(&received);
        assert_eq!(sends.len(), 1, "{sends:?}");
        state.apply_remote_message_sent("remote".into(), "agent-other".into(), sends[0].3, Ok(()));
        assert!(remote_draft_text(&state, "agent-other").is_empty());
        state.open_remote_agent("remote", "agent-review");
        assert_eq!(remote_draft_text(&state, "agent-review"), "draft-review");
        state.open_remote_agent("remote", "agent-other");
        assert!(remote_draft_text(&state, "agent-other").is_empty());
    }

    #[test]
    fn remote_agent_accepted_send_clears_draft_after_switching_away() {
        let (mut state, received, _events) = remote_state(false);
        set_remote_draft(&mut state, "agent-review", "first");
        state.send_remote_message();
        let first = remote_sends(&received);
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(first[0].1, "agent-review");
        let first_id = first[0].4.clone();

        // Move to another remote agent while the send is still in flight.
        state.open_remote_agent("remote", "agent-other");
        state.apply_remote_message_sent("remote".into(), "agent-review".into(), first[0].3, Ok(()));

        // Returning to the sent agent finds no draft, and sending the same text again is a
        // fresh message rather than a resend of the accepted one (#544).
        state.open_remote_agent("remote", "agent-review");
        assert!(!state.remote_agent.as_ref().unwrap().sending);
        assert!(remote_draft_text(&state, "agent-review").is_empty());
        assert!(state.composer.text.is_empty());
        set_remote_draft(&mut state, "agent-review", "first");
        state.send_remote_message();
        let second = remote_sends(&received);
        assert_eq!(second.len(), 1, "{second:?}");
        assert_ne!(second[0].4, first_id);
    }

    #[test]
    fn remote_agent_composer_retry_reuses_message_id_only_for_unchanged_content() {
        let (mut state, received, _events) = remote_state(false);
        set_remote_draft(&mut state, "agent-review", "hello");

        // A failed send keeps its message id for an unchanged retry.
        state.send_remote_message();
        let first = remote_sends(&received);
        assert_eq!(first.len(), 1, "{first:?}");
        let first_id = first[0].4.clone();
        assert!(!first_id.is_empty());
        state.apply_remote_message_sent(
            "remote".into(),
            "agent-review".into(),
            first[0].3,
            Err("timeout".into()),
        );
        state.send_remote_message();
        let second = remote_sends(&received);
        assert_eq!(second.len(), 1, "{second:?}");
        assert_eq!(second[0].4, first_id);
        state.apply_remote_message_sent(
            "remote".into(),
            "agent-review".into(),
            second[0].3,
            Err("timeout".into()),
        );

        // Changed content gets a new message id, which a retry of that content reuses.
        set_remote_draft(&mut state, "agent-review", "hello again");
        state.send_remote_message();
        let third = remote_sends(&received);
        assert_eq!(third.len(), 1, "{third:?}");
        let third_id = third[0].4.clone();
        assert_ne!(third_id, first_id);
        state.apply_remote_message_sent(
            "remote".into(),
            "agent-review".into(),
            third[0].3,
            Err("timeout".into()),
        );
        state.send_remote_message();
        let fourth = remote_sends(&received);
        assert_eq!(fourth.len(), 1, "{fourth:?}");
        assert_eq!(fourth[0].4, third_id);

        // A successful send forgets the id; sending the same text again starts fresh.
        state.apply_remote_message_sent(
            "remote".into(),
            "agent-review".into(),
            fourth[0].3,
            Ok(()),
        );
        set_remote_draft(&mut state, "agent-review", "hello again");
        state.send_remote_message();
        let fifth = remote_sends(&received);
        assert_eq!(fifth.len(), 1, "{fifth:?}");
        assert_ne!(fifth[0].4, third_id);
        assert_ne!(fifth[0].4, first_id);
    }

    #[test]
    fn remote_agent_message_ids_are_per_agent() {
        let (mut state, received, _events) = remote_state(false);
        set_remote_draft(&mut state, "agent-review", "hello");
        state.send_remote_message();
        let first = remote_sends(&received);
        assert_eq!(first.len(), 1, "{first:?}");
        let first_id = first[0].4.clone();
        state.apply_remote_message_sent(
            "remote".into(),
            "agent-review".into(),
            first[0].3,
            Err("timeout".into()),
        );

        state.open_remote_agent("remote", "agent-other");
        set_remote_draft(&mut state, "agent-other", "hello");
        state.send_remote_message();
        let other = remote_sends(&received);
        assert_eq!(other.len(), 1, "{other:?}");
        assert_ne!(other[0].4, first_id);
    }

    #[test]
    fn remote_agent_composer_send_button_keeps_draft_and_shows_failure() {
        let (state, received, events) = remote_state(false);
        let mut rt = runtime(state);
        rt.frame(0.0);
        set_remote_draft(&mut rt.state, "agent-review", "hello");
        rt.frame(0.01);
        rt.click("remote-composer-remote-send");
        let sends = remote_sends(&received);
        assert_eq!(sends.len(), 1, "{sends:?}");
        assert_eq!(sends[0].0, "remote");
        assert_eq!(sends[0].1, "agent-review");
        assert_eq!(sends[0].2, "hello");
        events
            .send(BridgeEvent::RemoteMessageSent {
                server_id: "remote".into(),
                agent_id: "agent-review".into(),
                request_id: sends[0].3,
                result: Err("offline".into()),
            })
            .unwrap();
        poll(&mut rt);
        let view = rt.state.remote_agent.as_ref().unwrap();
        assert!(!view.sending);
        assert_eq!(view.send_error.as_deref(), Some("offline"));
        assert_eq!(rt.state.composer.text, "hello");
        assert_eq!(remote_draft_text(&rt.state, "agent-review"), "hello");
        assert!(rt.find("remote-agent-send-error").is_some());
        assert!(remote_sends(&received).is_empty());
    }

    fn remote_entry(id: &str, epoch: &str, seq: u64, body: &str) -> crate::state::TimelineEntry {
        crate::state::TimelineEntry {
            id: id.into(),
            kind: crate::state::TimelineKind::User,
            body: body.into(),
            position: Some(Box::new(crate::state::TimelinePosition {
                epoch: epoch.into(),
                seq,
                seq_end: seq,
                covers: vec![],
            })),
            ..Default::default()
        }
    }

    fn remote_cursor(epoch: &str, seq: u64) -> paseo_protocol::AgentTimelineCursor {
        paseo_protocol::AgentTimelineCursor {
            epoch: epoch.into(),
            seq,
        }
    }

    fn remote_ids(state: &State) -> Vec<String> {
        state
            .remote_agent
            .as_ref()
            .unwrap()
            .session
            .timeline
            .iter()
            .map(|entry| entry.id.clone())
            .collect()
    }

    #[test]
    fn remote_agent_page_keeps_the_agents_workspace_id() {
        use crate::bridge::RemoteAgentPage;
        let (mut state, _received, _events) = remote_state(false);
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                workspace_id: Some("ws-remote".into()),
                ..Default::default()
            }),
        );
        assert_eq!(
            state.remote_agent.as_ref().unwrap().workspace_id.as_deref(),
            Some("ws-remote")
        );
        // A later page read without a snapshot keeps the workspace id.
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                reset: true,
                ..Default::default()
            }),
        );
        assert_eq!(
            state.remote_agent.as_ref().unwrap().workspace_id.as_deref(),
            Some("ws-remote")
        );
    }

    #[test]
    fn remote_agent_same_epoch_retirements_remove_retired_loaded_rows() {
        use crate::bridge::RemoteAgentPage;
        let (mut state, _received, _events) = remote_state(false);
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("e".into()),
                active_segment_start_seq: Some(2),
                entries: vec![remote_entry("new", "e", 3, "Latest")],
                start_cursor: Some(remote_cursor("e", 3)),
                has_older: true,
                ..Default::default()
            }),
        );
        state.remote_agent.as_mut().unwrap().pending_before = Some(remote_cursor("e", 3));
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("e".into()),
                entries: vec![
                    remote_entry("old-retired", "e", 1, "Retired prompt"),
                    remote_entry("old-kept", "e", 2, "Kept prompt"),
                ],
                start_cursor: Some(remote_cursor("e", 1)),
                has_older: false,
                ..Default::default()
            }),
        );
        assert_eq!(remote_ids(&state), ["old-retired", "old-kept", "new"]);
        assert!(state.remote_agent.as_ref().unwrap().loaded_older);

        // A same-epoch tail read after the rewind retires seq 1 and drops that loaded row.
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("e".into()),
                retirements: vec![paseo_protocol::AgentTimelineRetirement {
                    seq: 2,
                    retire_from_seq: 1,
                }],
                active_segment_start_seq: Some(4),
                entries: vec![
                    remote_entry("new", "e", 3, "Latest updated"),
                    remote_entry("newer", "e", 4, "Newest"),
                ],
                start_cursor: Some(remote_cursor("e", 2)),
                has_older: true,
                ..Default::default()
            }),
        );
        assert_eq!(remote_ids(&state), ["old-kept", "new", "newer"]);
        let view = state.remote_agent.as_ref().unwrap();
        assert!(view.loaded_older);
        assert_eq!(view.active_segment_start_seq, Some(4));
    }

    #[test]
    fn remote_agent_epoch_change_replaces_loaded_older_rows_without_reset() {
        use crate::bridge::RemoteAgentPage;
        let (mut state, _received, _events) = remote_state(false);
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("old".into()),
                active_segment_start_seq: Some(5),
                entries: vec![remote_entry("new", "old", 2, "Old epoch latest")],
                start_cursor: Some(remote_cursor("old", 2)),
                has_older: true,
                ..Default::default()
            }),
        );
        state.remote_agent.as_mut().unwrap().pending_before = Some(remote_cursor("old", 2));
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("old".into()),
                entries: vec![remote_entry("old", "old", 1, "Old epoch older")],
                start_cursor: Some(remote_cursor("old", 1)),
                has_older: false,
                ..Default::default()
            }),
        );
        assert_eq!(remote_ids(&state), ["old", "new"]);
        assert!(state.remote_agent.as_ref().unwrap().loaded_older);

        // A tail read in another epoch replaces the loaded older rows even with reset false.
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("new".into()),
                active_segment_start_seq: Some(1),
                entries: vec![remote_entry("fresh", "new", 1, "New epoch")],
                start_cursor: Some(remote_cursor("new", 1)),
                has_older: false,
                ..Default::default()
            }),
        );
        assert_eq!(remote_ids(&state), ["fresh"]);
        let view = state.remote_agent.as_ref().unwrap();
        assert!(!view.loaded_older);
        assert_eq!(view.epoch.as_deref(), Some("new"));
        assert_eq!(view.active_segment_start_seq, Some(1));
        assert_eq!(view.start_cursor, Some(remote_cursor("new", 1)));
        assert!(!view.has_older);
    }

    #[test]
    fn remote_agent_live_entries_apply_only_to_the_displayed_agent() {
        use crate::bridge::RemoteAgentLiveEvent;
        let (mut state, _received, _events) = remote_state(false);
        state.apply_remote_agent_live(
            "remote",
            "agent-review",
            RemoteAgentLiveEvent::Entry(remote_entry("live-1", "e", 1, "Live row")),
        );
        assert_eq!(remote_ids(&state), ["live-1"]);
        assert!(state.remote_agent.as_ref().unwrap().live);
        // A live event for another agent on the same host is dropped.
        state.apply_remote_agent_live(
            "remote",
            "agent-other",
            RemoteAgentLiveEvent::Entry(remote_entry("other-1", "e", 2, "Other")),
        );
        // A live event for the same agent id on another host is dropped too.
        state.apply_remote_agent_live(
            "other",
            "agent-review",
            RemoteAgentLiveEvent::Entry(remote_entry("other-2", "e", 3, "Other host")),
        );
        assert_eq!(remote_ids(&state), ["live-1"]);
    }

    #[test]
    fn remote_agent_live_rewind_retires_rows_and_ignores_other_epochs() {
        use crate::bridge::{RemoteAgentLiveEvent, RemoteAgentPage};
        let (mut state, _received, _events) = remote_state(false);
        state.apply_remote_agent_live(
            "remote",
            "agent-review",
            RemoteAgentLiveEvent::Page(RemoteAgentPage {
                reset: true,
                epoch: Some("e".into()),
                entries: vec![
                    remote_entry("a", "e", 1, "A"),
                    remote_entry("b", "e", 2, "B"),
                    remote_entry("c", "e", 3, "C"),
                ],
                ..Default::default()
            }),
        );
        assert_eq!(remote_ids(&state), ["a", "b", "c"]);
        // A rewind in another epoch is not applied to the shown rows.
        state.apply_remote_agent_live(
            "remote",
            "agent-review",
            RemoteAgentLiveEvent::Rewind {
                epoch: "other".into(),
                seq: 3,
                retire_from_seq: 1,
            },
        );
        assert_eq!(remote_ids(&state), ["a", "b", "c"]);
        // Retiring seq 2 removes row b; row c at seq 3 stays.
        state.apply_remote_agent_live(
            "remote",
            "agent-review",
            RemoteAgentLiveEvent::Rewind {
                epoch: "e".into(),
                seq: 3,
                retire_from_seq: 2,
            },
        );
        assert_eq!(remote_ids(&state), ["a", "c"]);
        // A late live row inside the retired range is dropped too.
        state.apply_remote_agent_live(
            "remote",
            "agent-review",
            RemoteAgentLiveEvent::Entry(remote_entry("late", "e", 2, "Late")),
        );
        assert_eq!(remote_ids(&state), ["a", "c"]);
    }

    fn remote_state_with_timeline(
        rewind: bool,
    ) -> (State, Receiver<BridgeCommand>, Sender<BridgeEvent>) {
        let (mut state, received, events) = remote_state(false);
        let view = state.remote_agent.as_mut().unwrap();
        view.session.id = "agent-review".into();
        let mut entry = remote_entry("prompt-1", "e", 1, "Rewind me");
        entry.message_id = Some("message-1".into());
        view.session.timeline.push(entry);
        if rewind {
            view.session.supports_rewind_conversation = true;
            view.supports_rewind = true;
        }
        (state, received, events)
    }

    #[test]
    fn remote_agent_permission_card_answers_through_the_peer_host() {
        use crate::state::{PendingPermission, PermissionTarget};
        let (mut state, received, events) = remote_state_with_timeline(false);
        state
            .remote_agent
            .as_mut()
            .unwrap()
            .pending_permissions
            .push(PendingPermission {
                kind: paseo_protocol::PermissionRequestKind::Tool,
                actions: Vec::new(),
                input: Default::default(),
                plan: None,
                preview: None,
                id: "perm-1".into(),
                workspace_id: "remote-workspace".into(),
                agent_id: "agent-review".into(),
                tool_name: "Bash".into(),
                summary: "Run a command".into(),
                detail: "ls".into(),
            });
        let mut rt = runtime(state);
        rt.frame(0.0);
        let approve = "remote-permission-approve-6:remote-12:agent-review-perm-1";
        assert!(rt.find(approve).is_some(), "remote permission card");
        rt.click(approve);
        rt.settle_all();
        rt.frame(0.016);
        let command = received
            .try_iter()
            .find(|command| matches!(command, BridgeCommand::RespondRemotePermission { .. }))
            .expect("remote permission response");
        let BridgeCommand::RespondRemotePermission {
            server_id,
            agent_id,
            permission_id,
            response,
        } = command
        else {
            unreachable!()
        };
        assert_eq!(server_id, "remote");
        assert_eq!(agent_id, "agent-review");
        assert_eq!(permission_id, "perm-1");
        assert!(matches!(
            response,
            paseo_protocol::AgentPermissionResponse::Allow { .. }
        ));
        let target = PermissionTarget::Remote {
            server_id: "remote".into(),
            agent_id: "agent-review".into(),
            permission_id: "perm-1".into(),
        };
        assert!(rt.state.permission_busy(&target));
        events
            .send(BridgeEvent::RemotePermissionResponded {
                server_id: "remote".into(),
                agent_id: "agent-review".into(),
                permission_id: "perm-1".into(),
                result: Err("offline".into()),
            })
            .unwrap();
        poll(&mut rt);
        assert!(!rt.state.permission_busy(&target));
        let error = rt
            .find("remote-permission-error-6:remote-12:agent-review-perm-1")
            .expect("permission error on the card");
        let elements = rt.elements();
        assert!(
            elements
                .iter()
                .any(|element| element.text.as_deref() == Some("offline")),
            "error text should be shown ({error:?})"
        );
    }

    #[test]
    fn remote_agent_rewind_uses_the_host_support() {
        let (state, received, _events) = remote_state_with_timeline(true);
        let mut rt = runtime(state);
        rt.frame(0.0);
        let trigger = "remote-agent-timeline-entry-prompt-1-rewind";
        assert!(rt.find(trigger).is_some(), "remote rewind menu");
        rt.click(trigger);
        rt.settle_all();
        rt.frame(0.016);
        let item = format!("{trigger}-conversation");
        assert!(rt.find(&item).is_some(), "conversation rewind item");
        rt.click(&item);
        rt.settle_all();
        rt.frame(0.032);
        let command = received
            .try_iter()
            .find(|command| matches!(command, BridgeCommand::RewindRemoteAgent { .. }))
            .expect("remote rewind command");
        let BridgeCommand::RewindRemoteAgent {
            server_id,
            agent_id,
            message_id,
            mode,
            ..
        } = command
        else {
            unreachable!()
        };
        assert_eq!(server_id, "remote");
        assert_eq!(agent_id, "agent-review");
        assert_eq!(message_id, "message-1");
        assert_eq!(mode, paseo_protocol::AgentRewindMode::Conversation);

        // A host without the rewind feature offers no rewind menu.
        let (state, _received, _events) = remote_state_with_timeline(false);
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(
            rt.find("remote-agent-timeline-entry-prompt-1-rewind")
                .is_none()
        );
    }

    #[test]
    fn remote_agent_page_keeps_live_permission_card_and_draft() {
        use crate::bridge::{RemoteAgentLiveEvent, RemoteAgentPage};
        use crate::state::{PendingPermission, PermissionTarget};
        let permission = |id: &str| PendingPermission {
            kind: paseo_protocol::PermissionRequestKind::Tool,
            actions: Vec::new(),
            input: Default::default(),
            plan: None,
            preview: None,
            id: id.into(),
            workspace_id: "remote-workspace".into(),
            agent_id: "agent-review".into(),
            tool_name: "Bash".into(),
            summary: "Run a command".into(),
            detail: "ls".into(),
        };
        let (mut state, _received, _events) = remote_state(false);
        state.apply_remote_agent_live(
            "remote",
            "agent-review",
            RemoteAgentLiveEvent::PermissionRequested(permission("perm-1")),
        );
        let target = PermissionTarget::Remote {
            server_id: "remote".into(),
            agent_id: "agent-review".into(),
            permission_id: "perm-1".into(),
        };
        {
            let draft = state.permission_draft_mut(&target);
            draft.answers.insert(
                0,
                crate::state::QuestionAnswer {
                    selected: vec![1],
                    other: rune::TextEdit::new("keep this draft"),
                },
            );
        }
        // A page read started before the request arrived carries an empty snapshot.
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                pending_permissions: Some(Vec::new()),
                ..Default::default()
            }),
        );
        let view = state.remote_agent.as_ref().unwrap();
        assert_eq!(view.pending_permissions.len(), 1);
        assert_eq!(view.pending_permissions[0].id, "perm-1");
        let draft = state.permission_draft(&target).expect("answer draft kept");
        assert_eq!(draft.answers[&0].other.text, "keep this draft");
        assert_eq!(draft.answers[&0].selected, vec![1]);

        // Without a live subscription, a page snapshot still replaces the pending list.
        let (mut state, _received, _events) = remote_state(false);
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                pending_permissions: Some(vec![permission("perm-2")]),
                ..Default::default()
            }),
        );
        assert_eq!(
            state
                .remote_agent
                .as_ref()
                .unwrap()
                .pending_permissions
                .len(),
            1
        );
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                pending_permissions: Some(Vec::new()),
                ..Default::default()
            }),
        );
        assert!(
            state
                .remote_agent
                .as_ref()
                .unwrap()
                .pending_permissions
                .is_empty()
        );
    }

    #[test]
    fn remote_agent_live_permissions_are_stored_and_resolved() {
        use crate::bridge::RemoteAgentLiveEvent;
        let (mut state, _received, _events) = remote_state(false);
        let permission = crate::state::PendingPermission {
            kind: paseo_protocol::PermissionRequestKind::Tool,
            actions: Vec::new(),
            input: Default::default(),
            plan: None,
            preview: None,
            id: "perm-1".into(),
            workspace_id: "remote-workspace".into(),
            agent_id: "agent-review".into(),
            tool_name: "Bash".into(),
            summary: "Run a command".into(),
            detail: "ls".into(),
        };
        state.apply_remote_agent_live(
            "remote",
            "agent-review",
            RemoteAgentLiveEvent::PermissionRequested(permission),
        );
        let view = state.remote_agent.as_ref().unwrap();
        assert_eq!(view.pending_permissions.len(), 1);
        assert_eq!(view.pending_permissions[0].id, "perm-1");
        assert_eq!(
            view.session.status,
            crate::state::AgentStatus::WaitingForPermission
        );
        // An event for another agent leaves the displayed view untouched.
        state.apply_remote_agent_live(
            "remote",
            "agent-other",
            RemoteAgentLiveEvent::PermissionResolved("perm-1".into()),
        );
        assert_eq!(
            state
                .remote_agent
                .as_ref()
                .unwrap()
                .pending_permissions
                .len(),
            1
        );
        state.apply_remote_agent_live(
            "remote",
            "agent-review",
            RemoteAgentLiveEvent::PermissionResolved("perm-1".into()),
        );
        assert!(
            state
                .remote_agent
                .as_ref()
                .unwrap()
                .pending_permissions
                .is_empty()
        );
    }

    #[test]
    fn remote_agent_composer_is_the_ordinary_composer_and_sends_attachments() {
        let (mut state, received, _events) = remote_state(false);
        state.compose.attachments.insert(
            remote_key("agent-review"),
            vec![crate::composer::ComposerAttachment {
                id: 1,
                name: "notes.txt".into(),
                size: 5,
                mime_type: "text/plain".into(),
                kind: crate::composer::AttachmentKind::Restored {
                    value: Box::new(paseo_protocol::AgentAttachment::UploadedFile {
                        id: "file-1".into(),
                        file_name: "notes.txt".into(),
                        mime_type: "text/plain".into(),
                        size: 5,
                        path: "/mock/uploads/file-1/notes.txt".into(),
                        role: None,
                    }),
                    source_id: None,
                    subtitle: None,
                },
            }],
        );
        set_remote_draft(&mut state, "agent-review", "see attached");
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.find("remote-composer-remote-composer-box").is_some());
        assert!(rt.find("remote-composer-remote-composer-attach").is_some());
        assert!(rt.find("remote-composer-remote-composer-model").is_some());
        assert!(
            rt.find("remote-composer-remote-composer-attachments")
                .is_some()
        );
        assert!(rt.find("remote-composer-remote-send").is_some());
        assert!(rt.find("remote-agent-input").is_none());
        rt.click("remote-composer-remote-send");
        let send = received
            .try_iter()
            .find(|command| matches!(command, BridgeCommand::SendRemoteMessage { .. }))
            .expect("remote send");
        let BridgeCommand::SendRemoteMessage {
            server_id,
            agent_id,
            text,
            images,
            attachments,
            ..
        } = send
        else {
            unreachable!()
        };
        assert_eq!(server_id, "remote");
        assert_eq!(agent_id, "agent-review");
        assert_eq!(text, "see attached");
        assert!(images.is_empty());
        assert_eq!(attachments.len(), 1);
        match &attachments[0] {
            paseo_protocol::AgentAttachment::UploadedFile { file_name, .. } => {
                assert_eq!(file_name, "notes.txt");
            }
            other => panic!("unexpected attachment: {other:?}"),
        }
    }

    #[test]
    fn remote_agent_reconnect_tail_replaces_rows_it_cannot_continue() {
        use crate::bridge::{RemoteAgentLiveEvent, RemoteAgentPage};
        let (mut state, _received, _events) = remote_state(false);
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("e".into()),
                entries: vec![
                    remote_entry("r3", "e", 3, "Three"),
                    remote_entry("r4", "e", 4, "Four"),
                ],
                start_cursor: Some(remote_cursor("e", 3)),
                has_older: true,
                ..Default::default()
            }),
        );
        state.remote_agent.as_mut().unwrap().pending_before = Some(remote_cursor("e", 3));
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("e".into()),
                entries: vec![
                    remote_entry("r1", "e", 1, "One"),
                    remote_entry("r2", "e", 2, "Two"),
                ],
                start_cursor: Some(remote_cursor("e", 1)),
                has_older: false,
                ..Default::default()
            }),
        );
        assert_eq!(remote_ids(&state), ["r1", "r2", "r3", "r4"]);
        assert!(state.remote_agent.as_ref().unwrap().loaded_older);

        // Reconnect: the tail page starts past the shown end (seq 4 -> seq 8), leaving a gap.
        state.apply_remote_agent_live(
            "remote",
            "agent-review",
            RemoteAgentLiveEvent::Page(RemoteAgentPage {
                reset: false,
                epoch: Some("e".into()),
                entries: vec![
                    remote_entry("r8", "e", 8, "Eight"),
                    remote_entry("r9", "e", 9, "Nine"),
                ],
                start_cursor: Some(remote_cursor("e", 8)),
                has_older: true,
                ..Default::default()
            }),
        );
        assert_eq!(remote_ids(&state), ["r8", "r9"]);
        let view = state.remote_agent.as_ref().unwrap();
        assert!(!view.loaded_older);
        assert_eq!(view.start_cursor, Some(remote_cursor("e", 8)));
        assert!(view.has_older);
    }

    #[test]
    fn remote_agent_live_rows_trim_and_keep_an_older_cursor() {
        use crate::bridge::RemoteAgentLiveEvent;
        use crate::timeline::MAX_LIVE_TIMELINE_ENTRIES;
        let (mut state, _received, _events) = remote_state(false);
        let total = MAX_LIVE_TIMELINE_ENTRIES + 2;
        for seq in 1..=total as u64 {
            state.apply_remote_agent_live(
                "remote",
                "agent-review",
                RemoteAgentLiveEvent::Entry(remote_entry(&format!("row-{seq}"), "e", seq, "Row")),
            );
        }
        let view = state.remote_agent.as_ref().unwrap();
        assert_eq!(view.session.timeline.len(), MAX_LIVE_TIMELINE_ENTRIES);
        assert_eq!(
            view.session.timeline.first().map(|entry| entry.id.as_str()),
            Some("row-3")
        );
        assert!(view.has_older);
        assert_eq!(view.start_cursor, Some(remote_cursor("e", 3)));
    }

    #[test]
    fn remote_agent_model_change_is_sent_to_the_displayed_host() {
        let (mut state, received, events) = remote_state(false);
        state.compose = crate::composer::ComposerStore::mock();
        {
            let view = state.remote_agent.as_mut().unwrap();
            view.session.config.provider = "claude".into();
            view.session.config.model = Some("claude-opus-5-5".into());
        }
        let mut rt = runtime(state);
        rt.frame(0.0);
        rt.click("remote-composer-remote-composer-model");
        let option = "remote-composer-remote-composer-model-claude-fable-5-2";
        assert!(rt.find(option).is_some(), "model menu option");
        rt.click(option);
        let command = received
            .try_iter()
            .find(|command| matches!(command, BridgeCommand::SetRemoteAgentConfig { .. }))
            .expect("remote config change");
        let BridgeCommand::SetRemoteAgentConfig {
            server_id,
            agent_id,
            provider,
            seq,
            change,
        } = command
        else {
            unreachable!()
        };
        assert_eq!(server_id, "remote");
        assert_eq!(agent_id, "agent-review");
        assert_eq!(provider, "claude");
        assert_eq!(
            change,
            crate::composer::ConfigChange::Model(Some("claude-fable-5-2".into()))
        );
        events
            .send(BridgeEvent::RemoteAgentConfigFinished {
                server_id: "remote".into(),
                agent_id: "agent-review".into(),
                seq,
                error: None,
                notice: None,
            })
            .unwrap();
        poll(&mut rt);
        assert_eq!(
            rt.state
                .remote_agent
                .as_ref()
                .unwrap()
                .session
                .config
                .model
                .as_deref(),
            Some("claude-fable-5-2")
        );
    }

    #[test]
    fn remote_agent_live_replacement_ignores_a_late_old_epoch_page() {
        use crate::bridge::{RemoteAgentLiveEvent, RemoteAgentPage};
        let (mut state, _received, _events) = remote_state(false);
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("old".into()),
                entries: vec![remote_entry("old", "old", 1, "Old")],
                start_cursor: Some(remote_cursor("old", 1)),
                has_older: true,
                ..Default::default()
            }),
        );
        // An older-page read in the old epoch is still in flight.
        let view = state.remote_agent.as_mut().unwrap();
        view.loading = true;
        view.pending_before = Some(remote_cursor("old", 1));

        // The live subscription replaces the timeline in a new epoch.
        state.apply_remote_agent_live(
            "remote",
            "agent-review",
            RemoteAgentLiveEvent::Page(RemoteAgentPage {
                reset: true,
                epoch: Some("new".into()),
                retirements: vec![paseo_protocol::AgentTimelineRetirement {
                    seq: 3,
                    retire_from_seq: 1,
                }],
                entries: vec![
                    remote_entry("fresh-3", "new", 3, "Fresh"),
                    remote_entry("fresh-4", "new", 4, "Fresh 2"),
                ],
                start_cursor: Some(remote_cursor("new", 4)),
                has_older: true,
                ..Default::default()
            }),
        );
        // A late reply for the old-epoch read must not roll the replacement back.
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("old".into()),
                entries: vec![remote_entry("stale", "old", 1, "Stale")],
                start_cursor: Some(remote_cursor("old", 1)),
                has_older: false,
                ..Default::default()
            }),
        );
        let view = state.remote_agent.as_ref().unwrap();
        assert_eq!(remote_ids(&state), ["fresh-3", "fresh-4"]);
        assert_eq!(view.epoch.as_deref(), Some("new"));
        assert!(view.retirements.contains_key(&("new".to_owned(), 3)));
        assert!(!view.loading);
        assert!(view.pending_before.is_none());
    }

    #[test]
    fn remote_agent_live_rows_keep_loaded_older_pages_past_the_row_cap() {
        use crate::bridge::{RemoteAgentLiveEvent, RemoteAgentPage};
        use crate::timeline::MAX_LIVE_TIMELINE_ENTRIES;
        let (mut state, _received, _events) = remote_state(false);
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("e".into()),
                entries: vec![
                    remote_entry("latest-100", "e", 100, "Latest"),
                    remote_entry("latest-101", "e", 101, "Latest 2"),
                ],
                start_cursor: Some(remote_cursor("e", 100)),
                has_older: true,
                ..Default::default()
            }),
        );
        // Load the older page, which pins all shown rows against the live row cap.
        state.remote_agent.as_mut().unwrap().request_id = 2;
        state.remote_agent.as_mut().unwrap().pending_before = Some(remote_cursor("e", 100));
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            2,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("e".into()),
                entries: vec![
                    remote_entry("old-97", "e", 97, "Old"),
                    remote_entry("old-98", "e", 98, "Old 2"),
                    remote_entry("old-99", "e", 99, "Old 3"),
                ],
                start_cursor: Some(remote_cursor("e", 97)),
                has_older: true,
                ..Default::default()
            }),
        );
        assert_eq!(
            remote_ids(&state),
            ["old-97", "old-98", "old-99", "latest-100", "latest-101"]
        );
        assert!(state.remote_agent.as_ref().unwrap().loaded_older);

        for seq in 102..102 + MAX_LIVE_TIMELINE_ENTRIES as u64 + 3 {
            state.apply_remote_agent_live(
                "remote",
                "agent-review",
                RemoteAgentLiveEvent::Entry(remote_entry(&format!("live-{seq}"), "e", seq, "Live")),
            );
        }
        let view = state.remote_agent.as_ref().unwrap();
        assert_eq!(view.session.timeline.len(), 5 + MAX_LIVE_TIMELINE_ENTRIES);
        let ids = remote_ids(&state);
        assert_eq!(ids[0], "old-97");
        assert_eq!(ids[2], "old-99");
        assert_eq!(ids[3], "latest-100");
        assert_eq!(ids[4], "latest-101");
        assert!(view.has_older);
    }

    #[test]
    fn remote_agent_cap_trim_keeps_the_oldest_cursor_for_loading_older_history() {
        use crate::bridge::{RemoteAgentLiveEvent, RemoteAgentPage};
        use crate::timeline::MAX_LIVE_TIMELINE_ENTRIES;
        let (mut state, received, _events) = remote_state(false);
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("e".into()),
                entries: vec![
                    remote_entry("latest-100", "e", 100, "Latest"),
                    remote_entry("latest-101", "e", 101, "Latest 2"),
                ],
                start_cursor: Some(remote_cursor("e", 100)),
                has_older: true,
                ..Default::default()
            }),
        );
        let view = state.remote_agent.as_mut().unwrap();
        view.request_id = 2;
        view.pending_before = Some(remote_cursor("e", 100));
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            2,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("e".into()),
                entries: vec![remote_entry("old-99", "e", 99, "Old")],
                start_cursor: Some(remote_cursor("e", 99)),
                has_older: true,
                ..Default::default()
            }),
        );
        assert_eq!(remote_ids(&state), ["old-99", "latest-100", "latest-101"]);

        for seq in 102..102 + MAX_LIVE_TIMELINE_ENTRIES as u64 + 3 {
            state.apply_remote_agent_live(
                "remote",
                "agent-review",
                RemoteAgentLiveEvent::Entry(remote_entry(&format!("live-{seq}"), "e", seq, "Live")),
            );
        }
        let view = state.remote_agent.as_ref().unwrap();
        assert_eq!(view.session.timeline.len(), 3 + MAX_LIVE_TIMELINE_ENTRIES);
        assert_eq!(remote_ids(&state)[0], "old-99");
        assert_eq!(view.start_cursor, Some(remote_cursor("e", 99)));
        assert!(view.has_older);

        while received.try_recv().is_ok() {}
        state.load_older_remote_agent("remote", "agent-review");
        let before = received.try_iter().find_map(|command| match command {
            BridgeCommand::FetchRemoteAgent { before, .. } => Some(before),
            _ => None,
        });
        assert_eq!(before, Some(Some(remote_cursor("e", 99))));
    }

    #[test]
    fn remote_agent_rewind_clearing_pinned_rows_moves_the_oldest_cursor_with_the_head() {
        use crate::bridge::{RemoteAgentLiveEvent, RemoteAgentPage};
        use crate::timeline::MAX_LIVE_TIMELINE_ENTRIES;
        let (mut state, _received, _events) = remote_state(false);
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            1,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("e".into()),
                entries: vec![
                    remote_entry("latest-100", "e", 100, "Latest"),
                    remote_entry("latest-101", "e", 101, "Latest 2"),
                ],
                start_cursor: Some(remote_cursor("e", 100)),
                has_older: true,
                ..Default::default()
            }),
        );
        // Load an older page, pinning the shown rows against the live row cap.
        state.remote_agent.as_mut().unwrap().request_id = 2;
        state.remote_agent.as_mut().unwrap().pending_before = Some(remote_cursor("e", 100));
        state.apply_remote_agent(
            "remote".into(),
            "agent-review".into(),
            2,
            Ok(RemoteAgentPage {
                reset: false,
                epoch: Some("e".into()),
                entries: vec![
                    remote_entry("old-97", "e", 97, "Old"),
                    remote_entry("old-98", "e", 98, "Old 2"),
                    remote_entry("old-99", "e", 99, "Old 3"),
                ],
                start_cursor: Some(remote_cursor("e", 97)),
                has_older: true,
                ..Default::default()
            }),
        );
        assert!(state.remote_agent.as_ref().unwrap().loaded_older);

        // The rewind retires every pinned row, leaving the protection marker behind.
        state.apply_remote_agent_live(
            "remote",
            "agent-review",
            RemoteAgentLiveEvent::Rewind {
                epoch: "e".into(),
                seq: 102,
                retire_from_seq: 1,
            },
        );
        assert!(remote_ids(&state).is_empty());

        for seq in 102..102 + MAX_LIVE_TIMELINE_ENTRIES as u64 + 3 {
            state.apply_remote_agent_live(
                "remote",
                "agent-review",
                RemoteAgentLiveEvent::Entry(remote_entry(&format!("live-{seq}"), "e", seq, "Live")),
            );
        }
        let view = state.remote_agent.as_ref().unwrap();
        assert_eq!(view.session.timeline.len(), MAX_LIVE_TIMELINE_ENTRIES);
        let head = 102 + 3;
        assert_eq!(remote_ids(&state)[0], format!("live-{head}"));
        assert_eq!(view.start_cursor, Some(remote_cursor("e", head)));
        assert!(view.has_older);
    }

    #[test]
    fn remote_agent_subscription_stops_when_the_workspace_is_hidden() {
        let (mut state, received, _events) = remote_state(false);
        let _ = received.try_iter().count();
        crate::state::open_settings(&mut state);
        assert_eq!(state.page, crate::state::Page::Settings);
        assert!(state.remote_agent.is_none());
        assert!(
            received
                .try_iter()
                .any(|command| matches!(command, BridgeCommand::UnwatchRemoteAgent { .. }))
        );

        state.open_remote_agent("remote", "agent-review");
        let _ = received.try_iter().count();
        crate::sidebar_actions::open_history(&mut state);
        assert_eq!(state.page, crate::state::Page::History);
        assert!(state.remote_agent.is_none());
        assert!(
            received
                .try_iter()
                .any(|command| matches!(command, BridgeCommand::UnwatchRemoteAgent { .. }))
        );

        state.open_remote_agent("remote", "agent-review");
        let _ = received.try_iter().count();
        state.open_schedules();
        assert_eq!(state.page, crate::state::Page::Schedules);
        assert!(state.remote_agent.is_none());
        assert!(
            received
                .try_iter()
                .any(|command| matches!(command, BridgeCommand::UnwatchRemoteAgent { .. }))
        );
    }

    #[test]
    fn remote_agent_reopening_the_same_target_keeps_its_live_view() {
        use crate::bridge::RemoteAgentLiveEvent;
        let (mut state, received, _events) = remote_state(false);
        state.apply_remote_agent_live(
            "remote",
            "agent-review",
            RemoteAgentLiveEvent::Entry(remote_entry("live-1", "e", 1, "Live row")),
        );
        let before_request_id = state.remote_agent.as_ref().unwrap().request_id;
        let _ = received.try_iter().count();

        state.open_remote_agent("remote", "agent-review");
        let view = state.remote_agent.as_ref().unwrap();
        assert!(view.live);
        assert_eq!(view.request_id, before_request_id);
        assert_eq!(remote_ids(&state), ["live-1"]);
        let commands: Vec<_> = received.try_iter().collect();
        assert!(
            !commands.iter().any(|command| matches!(
                command,
                BridgeCommand::WatchRemoteAgent { .. } | BridgeCommand::FetchRemoteAgent { .. }
            )),
            "{commands:?}"
        );
    }
}
