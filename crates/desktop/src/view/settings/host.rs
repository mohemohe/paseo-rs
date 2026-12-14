use super::*;
use crate::state::host_display_label;

pub(super) fn header(state: &State, t: &Theme) -> El {
    let dot = match state.connection {
        ConnectionStatus::Connected { .. } => t.status_dot_success,
        ConnectionStatus::Connecting { .. } => t.status_dot_warning,
        ConnectionStatus::Disconnected { .. } => t.status_dot_danger,
    };
    let version = state
        .server_info
        .as_ref()
        .and_then(|info| info.version.as_deref())
        .filter(|v| !v.is_empty());
    row()
        .key("settings-host-header")
        .w_full()
        .px(8.0)
        .py(6.0)
        .gap(8.0)
        .center_y()
        .child(
            el().role("status")
                .label(state.connection.label())
                .size(7.0, 7.0)
                .radius(3.5)
                .fill(dot),
        )
        .child(
            text(host_display_label(state))
                .key("settings-host-label")
                .font(type_scale::base_medium())
                .color(t.foreground)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .children(version.map(|version| {
            text(version.to_owned())
                .key("settings-host-version")
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .shrink()
                .truncate()
        }))
}
