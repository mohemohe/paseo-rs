//! Links that another application opens, such as `vscode://` and `mailto:`: which ones may open,
//! and the confirmation before they do (upstream `external-protocol` and
//! `@getpaseo/protocol/link-classification.ts`).

use rune::{El, col, row, text};
use rune_kit::{Dialog, Kit};

use crate::i18n::{tr, trf};
use crate::state::{MockOutgoingAction, State, VisibleError};
use crate::theme::{Theme, type_scale};
use crate::view::action_button;
use crate::view::settings::switch;
use crate::{editors, file_links};

/// Upstream `HARD_BLOCKED_EXTERNAL_PROTOCOLS`: schemes that run code, read files or reach into
/// the system.
const BLOCKED: &[&str] = &[
    "javascript",
    "vbscript",
    "data",
    "blob",
    "about",
    "file",
    "smb",
    "afp",
    "nfs",
    "ms-msdt",
    "search-ms",
    "ms-appinstaller",
    "mhtml",
    "intent",
    "content",
    "android-app",
];

/// A link waiting for the user's word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExternalLink {
    /// The scheme with its colon, as upstream shows and stores it.
    pub protocol: String,
    pub url: String,
    /// Whether to stop asking about this scheme.
    pub always: bool,
}

/// Whether `protocol` (`vscode:`) may ever be opened in another application (upstream
/// `normalizePersistedExternalProtocol`).
pub(crate) fn is_external_protocol(protocol: &str) -> bool {
    let Some(scheme) = protocol.strip_suffix(':') else {
        return false;
    };
    scheme.starts_with(|c: char| c.is_ascii_lowercase())
        && scheme
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"+.-".contains(&c))
        && !matches!(scheme, "http" | "https" | "paseo")
        && !BLOCKED.contains(&scheme)
}

/// The scheme and address of a link another application opens (upstream `classifyLink`).
pub(crate) fn classify(target: &str) -> Option<ExternalLink> {
    // `README.md:12` is a path, not a scheme.
    if file_links::is_found_path_target(target) || file_links::file_link_location(target).is_some()
    {
        return None;
    }
    let url = url::Url::parse(target).ok()?;
    let protocol = format!("{}:", url.scheme());
    is_external_protocol(&protocol).then(|| ExternalLink {
        protocol,
        url: url.into(),
        always: false,
    })
}

/// Opens a link in another application, once the user allows its scheme. Returns whether the
/// target was one.
pub(crate) fn open(state: &mut State, target: &str) -> bool {
    let Some(link) = classify(target) else {
        return false;
    };
    if state.prefs.external_protocols().contains(&link.protocol) {
        launch(state, &link.url);
    } else {
        state.external_link = Some(link);
    }
    true
}

fn confirm(state: &mut State) {
    let Some(link) = state.external_link.take() else {
        return;
    };
    if link.always {
        state.prefs.allow_external_protocol(&link.protocol);
    }
    launch(state, &link.url);
}

fn launch(state: &mut State, url: &str) {
    if !state.live_mode {
        state
            .outgoing_actions
            .push(MockOutgoingAction::ExternalUrlRequested {
                url: url.to_owned(),
            });
        return;
    }
    if let Err(message) = editors::open_external_app_url(state.settings.lang(), url) {
        state.visible_error = Some(VisibleError {
            title: tr(state.settings.lang(), "リンクを開けませんでした").to_owned(),
            message,
        });
    }
}

/// The confirmation before a link opens in another application.
pub(crate) fn dialog(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let Some(link) = &state.external_link else {
        return;
    };
    let lang = state.settings.lang();
    let title = tr(lang, "外部リンクを開く");
    let always = trf(lang, "{0} リンクを常に許可する", &[&link.protocol]);
    let cancel = |state: &mut State| state.external_link = None;
    let muted = |label: String| {
        text(label)
            .w_full()
            .wrap()
            .font(type_scale::base())
            .color(t.foreground_muted)
    };
    let (no, yes) = (tr(lang, "キャンセル"), tr(lang, "開く"));
    let actions = row()
        .gap(8.0)
        .child(action_button(
            "external-protocol-prompt-cancel",
            no,
            no,
            true,
            t.surface3,
            t.foreground,
            move |state, _| cancel(state),
        ))
        .child(action_button(
            "external-protocol-prompt-open",
            yes,
            yes,
            true,
            t.accent,
            t.accent_foreground,
            |state, _| confirm(state),
        ));
    Dialog::new("external-protocol-prompt", title)
        .open(true)
        .width(460.0)
        .fit()
        .header(false)
        .child(
            col()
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
                .child(muted(trf(
                    lang,
                    "「{0}」リンクを別のアプリで開きますか？",
                    &[&link.protocol],
                )))
                .child(muted(link.url.clone()).key("external-protocol-prompt-url"))
                .child(
                    row()
                        .w_full()
                        .center_y()
                        .gap(12.0)
                        .child(
                            text(always.clone())
                                .grow(1.0)
                                .shrink()
                                .wrap()
                                .font(type_scale::base())
                                .color(t.foreground),
                        )
                        .child(switch(
                            "external-protocol-prompt-always-allow",
                            always,
                            link.always,
                            false,
                            t,
                            |state| {
                                if let Some(link) = &mut state.external_link {
                                    link.always = !link.always;
                                }
                            },
                        )),
                ),
        )
        .footer(actions)
        .on_close(cancel)
        .build(kit, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn only_schemes_of_other_apps_open_outside() {
        let link = |target: &str| classify(target).map(|link| (link.protocol, link.url));
        let opens = |protocol: &str, url: &str| Some((protocol.to_owned(), url.to_owned()));
        assert_eq!(
            link("vscode://file/tmp/a.rs:3"),
            opens("vscode:", "vscode://file/tmp/a.rs:3")
        );
        assert_eq!(link("TEL:5550100"), opens("tel:", "tel:5550100"));
        assert_eq!(link("mailto:a@b.test"), opens("mailto:", "mailto:a@b.test"));
        for none in [
            "https://example.com",
            "paseo://agent",
            "javascript:alert(1)",
            "file:///etc/hosts",
            "README.md:12",
            "src/a.rs",
            "C:/work/a.txt",
            "paseo-prose:src/a.rs",
            "",
        ] {
            assert_eq!(link(none), None, "{none}");
        }
    }

    #[test]
    fn every_window_follows_the_approvals() {
        use crate::live::WindowRole;
        use crate::preferences::PreferenceStore;
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("storage.json");
        let open = |role| PreferenceStore::load_for_window(path.clone(), role);
        let mut main = open(WindowRole::Primary);
        let mut project = open(WindowRole::Project);
        project.allow_external_protocol("vscode:");
        project.allow_external_protocol("mailto:");
        assert_eq!(main.external_protocols(), ["mailto:", "vscode:"]);
        assert!(main.reset_external_protocols());
        assert!(project.external_protocols().is_empty());
    }

    #[test]
    fn a_link_asks_first_and_the_settings_forget_the_answer() {
        let mut rt = Runtime::new(
            State::default(),
            crate::view,
            (1280., 800.),
            Env::new(true, 1.),
        );
        rt.frame(0.);
        let ask = |rt: &mut Runtime<State>| {
            rt.update(|state, _| {
                crate::sidebar_actions::open_timeline_link_at(state, None, "vscode://x/y", None);
            });
            rt.frame(0.5);
        };
        let opened = |rt: &Runtime<State>| rt.state.outgoing_actions.len();
        ask(&mut rt);
        rt.click("external-protocol-prompt-cancel");
        rt.frame(0.5);
        assert!(rt.state.external_link.is_none());
        assert_eq!(opened(&rt), 0);
        ask(&mut rt);
        rt.click("external-protocol-prompt-open");
        rt.frame(0.5);
        assert_eq!(
            rt.state.outgoing_actions,
            [MockOutgoingAction::ExternalUrlRequested {
                url: "vscode://x/y".into()
            }]
        );
        // Allowed once, it asks again; allowed for good, it does not.
        ask(&mut rt);
        rt.click("external-protocol-prompt-always-allow");
        rt.frame(0.5);
        rt.click("external-protocol-prompt-open");
        rt.frame(0.5);
        ask(&mut rt);
        assert!(rt.state.external_link.is_none());
        assert_eq!(opened(&rt), 3);
        assert_eq!(rt.state.prefs.external_protocols(), ["vscode:"]);
        rt.click("sidebar-settings");
        rt.frame(0.5);
        rt.click("settings-external-app-links-reset");
        rt.frame(0.5);
        assert!(rt.state.prefs.external_protocols().is_empty());
    }
}
