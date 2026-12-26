use super::host::{display_label, status_label};
use super::*;
use crate::state::{open_add_host, remove_connected_host, toggle_connected_host};
use crate::view::action_button;
use paseo_protocol::ConnectedHost;
use rune_kit::{Dialog, Kit};

pub(super) fn host_card(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let form = &state.host_management;
    let active = state.is_connected() && !form.pending;
    let mut rows: Vec<_> = state
        .connected_hosts
        .iter()
        .map(|host| registration_row(lang, host, active, t))
        .collect();
    if form.adding.is_none()
        && form.removing.is_none()
        && let Some(error) = &form.error
    {
        rows.push(message_row(
            "connected-host-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ));
    }
    rows.push(
        row()
            .w_full()
            .padding(12.0)
            .justify_end()
            .child(action_button(
                "connected-host-add",
                tr(lang, "ホストを追加"),
                tr(lang, "ホストを追加"),
                active,
                t.surface3,
                t.foreground,
                |s, _| open_add_host(s),
            )),
    );
    section(
        "settings-connected-hosts",
        tr(lang, "接続されているホスト"),
        t,
    )
    .child(card("settings-connected-hosts-card", rows, t))
}

fn registration_row(lang: Lang, host: &ConnectedHost, active: bool, t: &Theme) -> El {
    let label = display_label(host);
    let mut details = vec![];
    if label != host.target_description {
        details.push(host.target_description.clone());
    }
    if let Some(id) = host.server_id.as_option() {
        details.push(id.chars().take(8).collect());
    }
    details.push(status_label(lang, host.status).into());
    if let Some(error) = host.error.as_option() {
        details.push(error.message.clone());
    }
    let id = host.registration_id.clone();
    let enabled = host.enabled;
    let toggle = switch(
        format!("connected-host-enabled-{id}"),
        trf(lang, "{0} を有効にする", &[label]),
        enabled,
        !active,
        t,
        move |s| toggle_connected_host(s, id.clone(), !enabled),
    );
    let id = host.registration_id.clone();
    let remove = action_button(
        format!("connected-host-remove-{id}"),
        tr(lang, "削除"),
        trf(lang, "{0} を削除", &[label]),
        active,
        t.surface3,
        t.status_danger,
        move |s, _| {
            s.host_management.error = None;
            s.host_management.removing = Some(id.clone());
        },
    );
    setting_row(
        label,
        Some(details.join(" · ")),
        Some(row().gap(12.0).center_y().child(toggle).child(remove)),
        t,
    )
    .key(format!("connected-host-{}", host.registration_id))
}

pub(super) fn cancel(state: &mut State) {
    if !state.host_management.pending {
        state.host_management = Default::default();
    }
}

pub(super) fn dialogs(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let lang = state.settings.lang();
    let management = &state.host_management;
    if !state.manager_supports("connectedHosts") {
        return;
    }
    if let Some(form) = &management.adding {
        super::add_host::dialog(state, form, t, kit, layer);
        return;
    }
    let Some(host) = management.removing.as_ref().and_then(|id| {
        let mut hosts = state.connected_hosts.iter();
        hosts.find(|host| &host.registration_id == id)
    }) else {
        return;
    };
    let title = tr(lang, "ホストを削除");
    let mut body = col()
        .w_full()
        .padding(20.0)
        .gap(12.0)
        .child(
            text(title)
                .w_full()
                .wrap()
                .font(type_scale::xl())
                .color(t.foreground),
        )
        .child(
            text(trf(
                lang,
                "{0} を接続されているホストから削除しますか？",
                &[display_label(host)],
            ))
            .w_full()
            .wrap()
            .font(type_scale::base())
            .color(t.foreground_muted),
        );
    if let Some(error) = &management.error {
        body.push_child(message_row(
            "connected-host-dialog-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ));
    }
    let actions = row()
        .gap(8.0)
        .child(action_button(
            "connected-host-cancel",
            tr(lang, "キャンセル"),
            tr(lang, "キャンセル"),
            !management.pending,
            t.surface3,
            t.foreground,
            |s, _| cancel(s),
        ))
        .child(action_button(
            "connected-host-remove-confirm",
            tr(lang, "削除"),
            title,
            state.is_connected() && !management.pending,
            t.destructive,
            Color::WHITE,
            |s, _| remove_connected_host(s),
        ));
    Dialog::new("connected-host-dialog", title)
        .open(true)
        .width(460.0)
        .fit()
        .header(false)
        .child(body)
        .footer(actions)
        .on_close(cancel)
        .build(kit, layer);
}
