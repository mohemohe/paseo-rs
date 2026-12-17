//! Host-held messages, between the agent pills and the composer input (upstream
//! `composer/queue/track.tsx` and `composer/queue/view.ts`).
use paseo_protocol::{
    QueuedItem, QueuedMessageSender, QueuedMessageState, QueuedNotificationEvent,
};
use rune::{El, Icon, ScrollSpec, col, icon, row, text};

use crate::i18n::{tr, trf};
use crate::icons;
use crate::state::State;
use crate::theme::{Theme, type_scale};
use crate::timeline::{TimelineEntry, TimelineKind};

static PAUSE: Icon = Icon {
    name: "lucide-pause",
    view: 24.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="1.5"><rect x="14" y="3" width="4" height="18" rx="1"/><rect x="6" y="3" width="4" height="18" rx="1"/></g>"#,
};

pub(super) fn track(state: &State, agent_id: &str, t: &Theme) -> Option<El> {
    let lang = state.settings.lang();
    let items = state.queued_items(agent_id);
    // A timeline commit may beat the queue's removal delta. Only hide dispatching
    // items, since a rejected send can remain queued with the same id.
    let visible: Vec<_> = items
        .iter()
        .filter(|item| {
            item.state != QueuedMessageState::Dispatching
                || !state.selected_agent().is_some_and(|agent| {
                    agent
                        .timeline
                        .iter()
                        .rev()
                        .any(|row| delivered(row, &item.id))
                })
        })
        .collect();
    if visible.is_empty() {
        return None;
    }
    let mut track = col().w_full().min_h(0.0).shrink().gap(8.0);
    if visible.len() == items.len() && state.queue_held(agent_id) {
        track.push_child(
            meta(
                &PAUSE,
                tr(lang, "メッセージを送信するまでキューは一時停止します"),
                t,
            )
            .px(16.0),
        );
    }
    let rows = visible
        .into_iter()
        .map(|item| queue_row(state, agent_id, item, t));
    Some(
        track.child(
            col()
                .key("composer-queue")
                .role("list")
                .label(tr(lang, "キュー内のメッセージ"))
                .w_full()
                .min_h(0.0)
                .shrink()
                .max_h(240.0)
                .scroll(ScrollSpec::default())
                .child(col().w_full().gap(8.0).children(rows)),
        ),
    )
}

fn delivered(row: &TimelineEntry, id: &str) -> bool {
    if row.kind == TimelineKind::User && row.turn_id.is_some() {
        return row.client_message_id.as_deref() == Some(id)
            || row.message_id.as_deref() == Some(id);
    }
    row.tool.as_ref().is_some_and(|tool| {
        ["paseo-agent-message:", "paseo-change-request:"]
            .into_iter()
            .any(|prefix| tool.call_id.strip_prefix(prefix) == Some(id))
    })
}

fn meta(glyph: &'static Icon, label: impl Into<String>, t: &Theme) -> El {
    row()
        .center_y()
        .gap(4.0)
        .child(icon(glyph, 12.0).color(t.foreground_muted))
        .child(
            text(label.into())
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .shrink()
                .truncate(),
        )
}

fn queue_row(state: &State, agent_id: &str, item: &QueuedItem, t: &Theme) -> El {
    use QueuedMessageSender as Sender;
    use QueuedNotificationEvent as Event;

    let lang = state.settings.lang();
    let mut body = col().grow(1.0).shrink().min_w(0.0).gap(4.0);
    let preview = match &item.sender {
        Sender::User => item.text.clone(),
        Sender::ChangeRequestUpdate { url } => {
            let label = if url.contains("/merge_requests/") {
                tr(lang, "MR の更新")
            } else {
                tr(lang, "PR の更新")
            };
            body.push_child(meta(&icons::GIT_PULL_REQUEST, label, t));
            url.clone()
        }
        Sender::AgentMessage {
            agent_id, title, ..
        }
        | Sender::AgentNotification {
            agent_id, title, ..
        } => {
            let sender = state
                .workspaces
                .iter()
                .flat_map(|w| &w.agents)
                .find(|a| &a.id == agent_id && !a.title.is_empty())
                .map(|a| a.title.as_str())
                .or_else(|| title.as_deref().filter(|s| !s.is_empty()))
                .unwrap_or(agent_id);
            let template = if let Sender::AgentNotification { event, .. } = &item.sender {
                match event {
                    Event::Finished => "{0} が完了",
                    Event::Errored => "{0} でエラー",
                    Event::PermissionRequired => "{0} に許可が必要",
                    Event::Closed => "{0} が終了",
                }
            } else {
                "{0} から送信"
            };
            body.push_child(meta(&icons::BOT, trf(lang, template, &[sender]), t));
            item.text.split_whitespace().collect::<Vec<_>>().join(" ")
        }
    };
    if !preview.is_empty() {
        body.push_child(
            text(preview)
                .font(type_scale::base())
                .color(t.foreground)
                .w_full()
                .max_lines(2),
        );
    }
    if let Some(attachments) = &item.attachments
        && !attachments.is_empty()
    {
        body.push_child(meta(
            &icons::PAPERCLIP,
            trf(lang, "添付 {0} 件", &[&attachments.len().to_string()]),
            t,
        ));
    }
    if let Some(switch) = &item.provider_switch {
        let provider = crate::bridge::provider_label(&switch.provider);
        body.push_child(meta(
            &icons::ARROW_RIGHT_LEFT,
            trf(lang, "{0} に切り替え", &[&provider]),
            t,
        ));
    }

    let busy = state.queue_item_busy(agent_id, &item.id);
    let button = |action: &str, glyph, label: &str, invoke: fn(&mut State, &str, &str)| {
        let key = format!("queue-{action}-{}", item.id);
        let button = super::toolbar_icon(&key, glyph, label, t.foreground_muted, t);
        if busy {
            return button.disabled(true).focusable(false).opacity(0.45);
        }
        let owner = agent_id.to_owned();
        let id = item.id.clone();
        button
            .preserve_focus_on_press(true)
            .on_press(move |state: &mut State| invoke(state, &owner, &id))
    };
    let mut actions = row().center_y().gap(4.0);
    // A restored draft cannot switch an existing agent's provider.
    if matches!(item.sender, Sender::User) && item.provider_switch.is_none() {
        actions.push_child(button(
            "edit",
            &icons::PENCIL,
            tr(lang, "キュー内のメッセージを編集"),
            |s, a, id| {
                s.withdraw_queued(a, id, true);
            },
        ));
    }
    actions.push_child(button(
        "send",
        &icons::ARROW_UP,
        tr(lang, "キュー内のメッセージを今すぐ送信"),
        |s, a, id| {
            s.promote_queued(a, id);
        },
    ));
    actions.push_child(button(
        "cancel",
        &icons::X,
        tr(lang, "キュー内のメッセージを取り消す"),
        |s, a, id| {
            s.withdraw_queued(a, id, false);
        },
    ));

    row()
        .key(format!("queue-row-{}", item.id))
        .role("listitem")
        .w_full()
        .center_y()
        .gap(8.0)
        .pl(16.0)
        .pr(8.0)
        .py(8.0)
        .fill(t.surface1)
        .radius(12.0)
        .border(1.0, t.border)
        .child(body)
        .child(actions)
}
