//! How each host looks on this device: its colour, its icon, and the badge its workspaces carry in
//! the sidebar (upstream `hosts/appearance.ts`).

use crate::agent_profile_appearance::{PROFILE_COLOR_KEYS, profile_color};
use crate::i18n::Lang;
use crate::icons;
use crate::preferences::HOST_APPEARANCE_KEY;
use crate::sidebar_model::IDENTITY_COLORS;
use crate::state::{ConnectionStatus, State, host_id, host_label_for};
use crate::theme::{Theme, metrics, type_scale};
use rune::{Color, El, Icon, color::hex, el, icon, row, text};
use serde_json::{Value, json};

/// A stored value, and its name in Japanese and English.
pub(crate) type Choice = (&'static str, &'static str, &'static str);

pub(crate) const ICONS: [Choice; 9] = [
    ("server", "サーバー", "Server"),
    ("laptop", "ノート PC", "Laptop"),
    ("desktop", "デスクトップ", "Desktop"),
    ("mini", "ミニ PC", "Mini"),
    ("workstation", "ワークステーション", "Workstation"),
    ("cloud", "クラウド", "Cloud"),
    ("container", "コンテナ", "Container"),
    ("board", "シングルボード PC", "Single-board PC"),
    ("terminal", "ターミナル", "Terminal"),
];

pub(crate) const COLORS: [Choice; 11] = [
    ("none", "デフォルト", "Default"),
    ("violet", "バイオレット", "Violet"),
    ("sky", "スカイ", "Sky"),
    ("emerald", "エメラルド", "Emerald"),
    ("orange", "オレンジ", "Orange"),
    ("pink", "ピンク", "Pink"),
    ("indigo", "インディゴ", "Indigo"),
    ("teal", "ティール", "Teal"),
    ("red", "レッド", "Red"),
    ("amber", "アンバー", "Amber"),
    ("blue", "ブルー", "Blue"),
];

pub(crate) const BADGES: [Choice; 3] = [
    ("name", "名前", "Name"),
    ("icon", "アイコンのみ", "Icon only"),
    ("hidden", "非表示", "Hidden"),
];

pub(crate) fn choice_label(lang: Lang, choice: &Choice) -> &'static str {
    match lang {
        Lang::Ja => choice.1,
        Lang::En => choice.2,
    }
}

fn find(choices: &'static [Choice], key: &str) -> Option<&'static Choice> {
    choices.iter().find(|choice| choice.0 == key.trim())
}

fn glyph(key: &str) -> &'static Icon {
    icons::named(match key {
        "desktop" => "monitor",
        "mini" => "computer",
        "workstation" => "pc-case",
        "board" => "cpu",
        other => other,
    })
}

/// The colour of a host's glyph and name; an uncoloured host is drawn like its neighbours.
fn ink(color: &str, t: &Theme) -> Color {
    profile_color(color, t.dark).unwrap_or(t.foreground_muted)
}

/// The filled dot a colour is picked by.
pub(crate) fn swatch(color: &str, t: &Theme) -> El {
    let dot = el().size(12., 12.).radius(6.);
    match PROFILE_COLOR_KEYS.iter().position(|key| *key == color) {
        Some(index) => {
            let value = IDENTITY_COLORS[index];
            dot.fill(hex(&format!("#{value:06x}")).unwrap_or(Color::BLACK))
        }
        None => dot.border(1., t.foreground_extra_muted),
    }
}

/// One host's stored look, with whatever it leaves out resolved.
pub(crate) struct HostLook {
    pub color: &'static str,
    /// The icon the user picked, or `None` while it follows the machine.
    pub chosen: Option<&'static Choice>,
    /// What the host says it runs on.
    pub detected: Option<&'static Choice>,
    /// `None` until it is known whether this is the local host.
    pub badge: Option<&'static Choice>,
}

impl HostLook {
    pub(crate) fn icon(&self) -> &'static str {
        self.chosen.or(self.detected).map_or("server", |c| c.0)
    }

    pub(crate) fn glyph(&self, size: f32, t: &Theme) -> El {
        icon(glyph(self.icon()), size).color(ink(self.color, t))
    }

    /// The badge as the sidebar draws it (upstream `HostBadge`), or `None` when it is hidden.
    pub(crate) fn badge(&self, key: String, label: &str, t: &Theme) -> Option<El> {
        let display = self.badge?.0;
        if display == "hidden" {
            return None;
        }
        let mut badge = row()
            .key(key)
            .role("text")
            .label(label.to_owned())
            .gap(3.)
            .center_y()
            .min_w(metrics::ICON_XS)
            // A long host name gives way before anything else on the line.
            .shrink_by(100.)
            .child(self.glyph(metrics::ICON_XS, t));
        if display == "name" {
            badge = badge.child(
                text(label.to_owned())
                    .font(type_scale::sm())
                    .color(ink(self.color, t))
                    .shrink()
                    .min_w(0.)
                    .truncate(),
            );
        }
        Some(badge)
    }
}

/// Whether `server_id` is the daemon on this computer; `None` until the manager has answered.
fn is_local(state: &State, server_id: &str) -> Option<bool> {
    let manager = host_id(state)?;
    if manager != server_id {
        return Some(false);
    }
    match &state.connection {
        ConnectionStatus::Connected { endpoint } | ConnectionStatus::Connecting { endpoint } => {
            Some(crate::bridge::local_workspace_endpoint(endpoint))
        }
        ConnectionStatus::Disconnected { .. } => None,
    }
}

fn machine_kind<'a>(state: &'a State, server_id: &str) -> Option<&'a str> {
    [
        &state.server_info,
        &state.manager_server_info,
        &state.remote_settings.info,
    ]
    .into_iter()
    .flatten()
    .filter(|info| info.server_id == server_id)
    .find_map(|info| info.machine_kind.as_deref())
    .or_else(|| {
        state
            .host_directories
            .get(server_id)?
            .machine_kind
            .as_deref()
    })
}

pub(crate) fn host_look(state: &State, server_id: &str) -> HostLook {
    let stored = state
        .prefs
        .get(HOST_APPEARANCE_KEY)
        .map_or(&Value::Null, |hosts| &hosts[server_id]);
    let text = |field: &str| stored[field].as_str().unwrap_or_default();
    HostLook {
        color: find(&COLORS, text("color")).map_or("none", |color| color.0),
        chosen: find(&ICONS, text("icon")),
        detected: machine_kind(state, server_id).and_then(|kind| find(&ICONS, kind)),
        badge: find(&BADGES, text("badgeDisplay")).or_else(|| {
            find(
                &BADGES,
                if is_local(state, server_id)? {
                    "hidden"
                } else {
                    "name"
                },
            )
        }),
    }
}

/// The badge the workspaces of `server_id` carry.
pub(crate) fn host_badge(state: &State, server_id: &str, key: String, t: &Theme) -> Option<El> {
    host_look(state, server_id).badge(key, &host_label_for(state, server_id), t)
}

/// A host's glyph with its connection's status dot (upstream `HostStatusIcon`).
pub(crate) fn status_icon(state: &State, server_id: &str, dot: Color, t: &Theme) -> El {
    el().size(14., 14.)
        .child(host_look(state, server_id).glyph(14., t))
        .child(
            el().pin(None, None, Some(-1.), Some(-1.))
                .size(6., 6.)
                .radius(3.)
                .fill(dot),
        )
}

/// Stores one field of a host's look; `None` puts it back to its default.
pub(crate) fn set_host_appearance(
    state: &mut State,
    server_id: &str,
    field: &str,
    value: Option<&str>,
) {
    let mut hosts = state
        .prefs
        .get(HOST_APPEARANCE_KEY)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let host = hosts
        .entry(server_id.to_owned())
        .or_insert_with(|| json!({}));
    if !host.is_object() {
        *host = json!({});
    }
    let fields = host.as_object_mut().expect("just made an object");
    match value {
        Some(value) => fields.insert(field.to_owned(), value.into()),
        None => fields.remove(field),
    };
    if fields.is_empty() {
        hosts.remove(server_id);
    }
    if hosts.is_empty() {
        state.prefs.remove(HOST_APPEARANCE_KEY);
    } else {
        state.prefs.set(HOST_APPEARANCE_KEY, hosts.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ServerInfoView;

    fn state(endpoint: &str) -> State {
        let mut state = State::default();
        state.connection = ConnectionStatus::Connected {
            endpoint: endpoint.into(),
        };
        state.server_info = Some(ServerInfoView {
            server_id: "me".into(),
            machine_kind: Some("laptop".into()),
            ..Default::default()
        });
        state
    }

    #[test]
    fn only_the_local_host_hides_its_badge_by_default() {
        let badge = |state: &State, id| host_look(state, id).badge.map(|badge| badge.0);
        let mut local = state("127.0.0.1:6767");
        assert_eq!(badge(&local, "me"), Some("hidden"));
        assert_eq!(badge(&local, "peer"), Some("name"));
        assert_eq!(badge(&state("build.example:6767"), "me"), Some("name"));
        set_host_appearance(&mut local, "me", "badgeDisplay", Some("icon"));
        assert_eq!(badge(&local, "me"), Some("icon"));
        local.server_info = None;
        assert_eq!(badge(&local, "peer"), None);
    }

    #[test]
    fn icons_follow_the_machine_until_one_is_picked_and_bad_values_are_ignored() {
        let mut state = state("127.0.0.1:6767");
        assert_eq!(host_look(&state, "me").icon(), "laptop");
        assert_eq!(host_look(&state, "peer").icon(), "server");
        set_host_appearance(&mut state, "me", "icon", Some("board"));
        set_host_appearance(&mut state, "me", "color", Some("sky"));
        let look = host_look(&state, "me");
        assert_eq!((look.icon(), look.color), ("board", "sky"));
        set_host_appearance(&mut state, "me", "icon", Some("spaceship"));
        set_host_appearance(&mut state, "me", "color", Some("plaid"));
        let look = host_look(&state, "me");
        assert_eq!((look.icon(), look.color), ("laptop", "none"));
        for field in ["icon", "color"] {
            set_host_appearance(&mut state, "me", field, None);
        }
        assert!(state.prefs.get(HOST_APPEARANCE_KEY).is_none());
    }

    #[test]
    fn every_choice_draws_its_own_glyph_or_colour() {
        for (key, ..) in ICONS {
            assert_ne!(glyph(key).name, icons::PLUG.name, "{key}");
        }
        for (key, ..) in &COLORS[1..] {
            assert!(PROFILE_COLOR_KEYS.contains(key), "{key}");
        }
    }
}
