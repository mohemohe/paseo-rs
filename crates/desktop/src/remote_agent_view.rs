//! Read-only detail view for an agent on another connected host (upstream's
//! `/h/{serverId}/agent/{agentId}` route). It shows the fetched timeline without a composer,
//! permissions or any other mutation; Back returns to the previous workspace view.

use rune::{El, col, icon, row, spacer, text};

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
                row()
                    .gap(6.0)
                    .center_y()
                    .child(
                        text(trf(lang, "{0} のエージェント", &[view.host_label.as_str()]))
                            .key("remote-agent-host")
                            .font(type_scale::meta())
                            .color(t.foreground_muted)
                            .truncate(),
                    )
                    .child(
                        text(tr(lang, "読み取り専用"))
                            .key("remote-agent-readonly")
                            .font(type_scale::meta())
                            .color(t.foreground_muted),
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
    if view.loading && view.session.timeline.is_empty() {
        body.push_child(col().key("remote-agent-loading").grow(1.0).center().child(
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
            body.push_child(row().w_full().center().pt(8.0).child(action_button(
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
                body.push_child(
                    text(tr(lang, "タイムラインに項目がありません"))
                        .key("remote-agent-empty")
                        .mt(24.0)
                        .font(type_scale::base())
                        .color(t.foreground_muted),
                );
            }
        } else {
            body.push_child(session::session_content(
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
