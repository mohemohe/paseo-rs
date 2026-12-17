//! Detail view for an agent on another connected host (upstream's
//! `/h/{serverId}/agent/{agentId}` route). It shows the fetched timeline with a plain-text
//! message box, permission cards and rewinds; Back returns to the previous workspace view.

use rune::{El, Key, KeyEvent, Tx, col, icon, row, spacer, text};
use rune_kit::TextArea;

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
        .pr(12.0)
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
    header.push_child(
        icon(crate::view::provider_icon(&view.session.provider), 16.0).color(t.foreground_muted),
    );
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
    let mut body = col()
        .key("remote-agent-body")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .items_center();
    if let Some(error) = &view.error {
        body.push_child(remote_error(lang, error, t));
    }
    let mut content = col()
        .key("remote-agent-content")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .items_center();
    if view.loading && view.session.timeline.is_empty() {
        content.push_child(col().key("remote-agent-loading").grow(1.0).center().child(
            session::history_spinner(
                "remote-agent-spinner".to_owned(),
                tr(lang, "リモートエージェントを読み込み中"),
                t,
            ),
        ));
    } else {
        if view.has_older && view.start_cursor.is_some() {
            let loading_label = tr(lang, "読み込み中…");
            let load_label = tr(lang, "以前の項目を読み込む");
            content.push_child(row().w_full().center().pt(8.0).child(action_button(
                "remote-agent-load-older",
                if view.loading {
                    loading_label
                } else {
                    load_label
                },
                load_label,
                !view.loading,
                t.surface3,
                t.foreground,
                |state, _| state.load_older_remote_agent(),
            )));
        }
        if view.session.timeline.is_empty() {
            if !view.loading && view.error.is_none() {
                content.push_child(
                    text(tr(lang, "タイムラインに項目がありません"))
                        .key("remote-agent-empty")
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
        } else {
            content.push_child(session::session_content(
                state,
                &view.session,
                t,
                chrome,
                layer,
                session::SessionAccess::Remote {
                    key_prefix: "remote-agent",
                    server_id: &view.server_id,
                },
                None,
            ));
        }
    }
    body.push_child(content);
    body.push_child(remote_composer(state, view, t));
    col()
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
        .on_escape(|state: &mut State, _| state.close_remote_agent())
}

/// Intercept Mod+Enter before TextArea handles plain Enter, as the main composer does.
fn remote_composer_key_preview(state: &mut State, event: &KeyEvent, _tx: &mut Tx) -> bool {
    if matches!(event.key, Key::Enter) && (event.mods.cmd || event.mods.ctrl) && !event.mods.shift {
        state.send_remote_message();
        return true;
    }
    false
}

fn remote_composer(state: &State, view: &RemoteAgentView, t: &Theme) -> El {
    let lang = state.settings.lang();
    let kit = crate::theme::composer_kit(t.dark);
    let placeholder = tr(lang, "リモートエージェントにメッセージを入力");
    let send_label = tr(lang, "送信する");
    let input = TextArea::new(&view.draft)
        .plain()
        .auto_grow(1, 6)
        .width(None)
        .placeholder(placeholder)
        .label(placeholder)
        .read_only(view.sending)
        .return_inserts_newline(
            state.settings.send_shortcut == crate::preferences::SendShortcut::ModEnter,
        )
        .on_key_preview(remote_composer_key_preview)
        .on_edit(|state: &mut State| state.remote_draft_mut())
        .on_submit(|state: &mut State, _tx| state.send_remote_message())
        .build(&kit)
        .key("remote-agent-input")
        .grow(1.0)
        .shrink()
        .min_w(0.0);
    let can_send = !view.sending && !view.draft.text.trim().is_empty();
    let mut column = col().w_full().gap(6.0);
    if let Some(error) = &view.send_error {
        column.push_child(
            text(error.clone())
                .key("remote-agent-send-error")
                .role("alert")
                .label(error.clone())
                .font(type_scale::sm())
                .color(t.status_danger)
                .wrap(),
        );
    }
    column.push_child(content_width(
        row()
            .key("remote-agent-composer")
            .role("form")
            .label(placeholder)
            .w_full()
            .items_end()
            .gap(8.0)
            .padding(8.0)
            .fill(t.surface1)
            .border(1.0, t.border)
            .radius(16.0)
            .child(input)
            .child(action_button(
                "remote-agent-send",
                send_label,
                send_label,
                can_send,
                t.surface3,
                t.foreground,
                |state, _| state.send_remote_message(),
            )),
    ));
    col().w_full().px(16.0).pb(16.0).pt(8.0).child(column)
}

fn remote_error(lang: Lang, message: &str, t: &Theme) -> El {
    let retry = tr(lang, "再試行");
    content_width(
        col()
            .key("remote-agent-error")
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
                "remote-agent-retry",
                retry,
                retry,
                true,
                t.surface2,
                t.foreground,
                |state, _| state.retry_remote_agent(),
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
            host_label: "Build".into(),
            request_id: 1,
            loading,
            pending_before: None,
            error: None,
            session: AgentSession::default(),
            start_cursor: None,
            has_older: false,
            loaded_older: false,
            epoch: None,
            retirements: Default::default(),
            active_segment_start_seq: None,
            live: false,
            pending_permissions: Default::default(),
            supports_rewind: false,
            rewind_applies_live: false,
            pending_rewind: None,
            draft: rune::TextEdit::new(""),
            sending: false,
            send_request_id: 0,
            send_error: None,
        });
        (state, received, events)
    }

    fn runtime(state: State) -> Runtime<State> {
        Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0))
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
        rt.update(|_, tx| tx.focus("remote-agent-input", false));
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
        let view = rt.state.remote_agent.as_ref().unwrap();
        assert!(view.sending);
        assert_eq!(view.draft.text, "hello\nworld");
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
        assert!(view.draft.text.is_empty());
        assert!(view.send_error.is_none());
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
        rt.update(|_, tx| tx.focus("remote-agent-input", false));
        rt.frame(0.01);
        rt.key(KeyEvent::from(Key::Text("hello".into())));
        rt.frame(0.02);
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(0.03);
        assert!(remote_sends(&received).is_empty());
        assert_eq!(
            rt.state.remote_agent.as_ref().unwrap().draft.text,
            "hello\n"
        );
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
        state
            .remote_agent
            .as_mut()
            .unwrap()
            .draft
            .replace_text("draft-review");

        // Switching to another remote agent starts empty and keeps the old draft.
        state.open_remote_agent("remote", "agent-other");
        assert!(state.remote_agent.as_ref().unwrap().draft.text.is_empty());
        state
            .remote_agent
            .as_mut()
            .unwrap()
            .draft
            .replace_text("draft-other");

        // Reopening the same remote agent (e.g. from its notification) restores its draft.
        state.open_remote_agent("remote", "agent-review");
        assert_eq!(
            state.remote_agent.as_ref().unwrap().draft.text,
            "draft-review"
        );
        state.open_remote_agent("remote", "agent-other");
        assert_eq!(
            state.remote_agent.as_ref().unwrap().draft.text,
            "draft-other"
        );

        // Leaving the remote view for a local agent keeps the draft too.
        state.close_remote_agent();
        state.open_remote_agent("remote", "agent-other");
        assert_eq!(
            state.remote_agent.as_ref().unwrap().draft.text,
            "draft-other"
        );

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
        assert_eq!(
            state.remote_agent.as_ref().unwrap().draft.text,
            "draft-other"
        );
        state.open_remote_agent("remote", "agent-review");
        state.open_remote_agent("remote", "agent-other");
        assert_eq!(
            state.remote_agent.as_ref().unwrap().draft.text,
            "draft-other"
        );

        // A successful send clears only the sent agent's draft.
        state.send_remote_message();
        let sends = remote_sends(&received);
        assert_eq!(sends.len(), 1, "{sends:?}");
        state.apply_remote_message_sent("remote".into(), "agent-other".into(), sends[0].3, Ok(()));
        assert!(state.remote_agent.as_ref().unwrap().draft.text.is_empty());
        state.open_remote_agent("remote", "agent-review");
        assert_eq!(
            state.remote_agent.as_ref().unwrap().draft.text,
            "draft-review"
        );
        state.open_remote_agent("remote", "agent-other");
        assert!(state.remote_agent.as_ref().unwrap().draft.text.is_empty());
    }

    #[test]
    fn remote_agent_accepted_send_clears_draft_after_switching_away() {
        let (mut state, received, _events) = remote_state(false);
        state
            .remote_agent
            .as_mut()
            .unwrap()
            .draft
            .replace_text("first");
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
        let view = state.remote_agent.as_ref().unwrap();
        assert!(view.draft.text.is_empty());
        assert!(!view.sending);
        state
            .remote_agent
            .as_mut()
            .unwrap()
            .draft
            .replace_text("first");
        state.send_remote_message();
        let second = remote_sends(&received);
        assert_eq!(second.len(), 1, "{second:?}");
        assert_ne!(second[0].4, first_id);
    }

    #[test]
    fn remote_agent_composer_retry_reuses_message_id_only_for_unchanged_content() {
        let (mut state, received, _events) = remote_state(false);
        state
            .remote_agent
            .as_mut()
            .unwrap()
            .draft
            .replace_text("hello");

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
        state
            .remote_agent
            .as_mut()
            .unwrap()
            .draft
            .replace_text("hello again");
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
        state
            .remote_agent
            .as_mut()
            .unwrap()
            .draft
            .replace_text("hello again");
        state.send_remote_message();
        let fifth = remote_sends(&received);
        assert_eq!(fifth.len(), 1, "{fifth:?}");
        assert_ne!(fifth[0].4, third_id);
        assert_ne!(fifth[0].4, first_id);
    }

    #[test]
    fn remote_agent_message_ids_are_per_agent() {
        let (mut state, received, _events) = remote_state(false);
        state
            .remote_agent
            .as_mut()
            .unwrap()
            .draft
            .replace_text("hello");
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
        state
            .remote_agent
            .as_mut()
            .unwrap()
            .draft
            .replace_text("hello");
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
        rt.state
            .remote_agent
            .as_mut()
            .unwrap()
            .draft
            .replace_text("hello");
        rt.frame(0.01);
        rt.click("remote-agent-send");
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
        assert_eq!(view.draft.text, "hello");
        assert_eq!(view.send_error.as_deref(), Some("offline"));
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
}
