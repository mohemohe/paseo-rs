//! The dialog that adds a connected host (upstream `hosts/add-host`).
use super::connected_hosts::cancel;
use super::*;
use crate::i18n::tr_en;
use crate::state::{
    AddHostForm, AddHostStep, choose_add_host_step, edit_add_host, open_add_host,
    submit_connected_host,
};
use rune::TextEdit;
use rune_kit::{Checkbox, Dialog, Kit, SegmentedControl, TextInput};

struct View<'a> {
    form: &'a AddHostForm,
    pending: bool,
    lang: Lang,
    t: &'a Theme,
    kit: &'a Kit,
}

pub(super) fn dialog(state: &State, form: &AddHostForm, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let lang = state.settings.lang();
    let view = View {
        form,
        pending: state.host_management.pending,
        lang,
        t,
        kit,
    };
    let mut body = col().w_full().padding(20.0).gap(16.0);
    // Each step is a dialog of its own, because a dialog focuses its first field when it opens.
    let (key, title, fields) = match form.step {
        AddHostStep::Method => ("add-host-method", "接続を追加", view.methods()),
        AddHostStep::Direct => ("add-host-direct", "直接接続", view.direct()),
        AddHostStep::Ssh => ("add-host-ssh", "リモート SSH", view.ssh()),
        AddHostStep::Link => ("add-host-link", "ペアリングリンクを貼り付け", view.link()),
    };
    let title = tr(lang, title);
    body = body.children(fields);
    if form.step != AddHostStep::Method {
        body.push_child(view.input(
            "connected-host-label",
            tr(lang, "表示名（任意）"),
            "",
            &form.label,
            |form| &mut form.label,
        ));
    }
    if let Some(error) = &state.host_management.error {
        body.push_child(
            text(error.clone())
                .key("connected-host-dialog-error")
                .role("alert")
                .label(error.clone())
                .w_full()
                .wrap()
                .font(type_scale::base())
                .color(t.status_danger),
        );
    }
    let mut dialog = Dialog::new(key, title)
        .open(true)
        .width(480.0)
        .fit()
        .close_label(tr(lang, "閉じる"))
        .close_disabled(view.pending)
        .child(body)
        .on_close(cancel);
    if form.step != AddHostStep::Method {
        dialog = dialog.footer(view.actions(state.is_connected()));
    }
    dialog.build(kit, layer);
}

impl View<'_> {
    fn methods(&self) -> Vec<El> {
        let relay = "暗号化されたリレー接続。";
        [
            (
                "add-host-method-direct",
                "link-2",
                "直接接続",
                "ローカルネットワークまたはVPN。",
                AddHostStep::Direct,
            ),
            (
                "add-host-method-remote-ssh",
                "terminal",
                "リモート SSH",
                "デスクトップの SSH クライアント経由で接続します。",
                AddHostStep::Ssh,
            ),
            (
                "add-host-method-pair-link",
                "clipboard-paste",
                "ペアリングリンクを貼り付け",
                relay,
                AddHostStep::Link,
            ),
        ]
        .into_iter()
        .map(|(key, glyph, title, description, step)| {
            let (title, t) = (tr(self.lang, title), self.t);
            let words = col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(4.0)
                .child(text(title).font(type_scale::base()).color(t.foreground))
                .child(
                    text(tr(self.lang, description))
                        .w_full()
                        .wrap()
                        .font(type_scale::base())
                        .color(t.foreground_muted),
                );
            row()
                .key(key)
                .role("button")
                .label(title)
                .focusable(true)
                .w_full()
                .center_y()
                .gap(16.0)
                .padding(16.0)
                .radius(12.0)
                .fill(t.surface2)
                .border(1.0, t.border)
                .hover_fill(t.interaction_highlight)
                .child(icon(icons::named(glyph), 18.0).color(t.foreground))
                .child(words)
                .on_press(move |s: &mut State| choose_add_host_step(s, step))
        })
        .collect()
    }

    fn direct(&self) -> Vec<El> {
        let (form, lang) = (self.form, self.lang);
        let mut mode = SegmentedControl::new(&[tr(lang, "フォーム"), "URI"], Some(form.uri.into()))
            .icons(&[Some(icons::named("form")), Some(icons::named("link"))])
            .width(None)
            .label(tr(lang, "直接接続"))
            .on_pick(|s: &mut State, i, _| {
                if !s.host_management.pending {
                    edit_add_host(s).set_uri_mode(i == 1);
                }
            });
        if !form.can_leave_uri() {
            mode = mode
                .segment_state(0, rune_kit::State::Disabled)
                .help(0, tr(lang, "ペアリングリンクはURIでのみ使用できます"));
        }
        let mode = mode.build(self.kit).key("connected-host-mode");
        if form.uri {
            let uri = self.connection(
                "connected-host-uri",
                "接続URI",
                "tcp://localhost:6767?ssl=true",
            );
            return vec![mode, uri];
        }
        let host = self.connection("connected-host-connection", "ホスト", "localhost");
        let port = self.input(
            "connected-host-port",
            tr(lang, "ポート"),
            "6767",
            &form.port,
            |form| &mut form.port,
        );
        let tls = Checkbox::new(form.use_tls)
            .label(tr(lang, "SSLを使用"))
            .on_toggle(|s: &mut State| {
                if !s.host_management.pending {
                    edit_add_host(s).toggle_tls();
                }
            })
            .build(self.kit)
            .key("connected-host-tls");
        vec![
            mode,
            row()
                .w_full()
                .gap(12.0)
                .child(el().grow(1.0).shrink().min_w(0.0).child(host))
                .child(el().w(112.0).child(port)),
            tls,
            self.password("パスワード"),
        ]
    }

    fn ssh(&self) -> Vec<El> {
        vec![
            self.helper("リモートホストで動作する Paseo デーモンに接続します。"),
            self.connection("connected-host-ssh", "SSH ホスト", "ssh://user@host"),
            self.password("デーモンのパスワード"),
        ]
    }

    fn link(&self) -> Vec<El> {
        vec![
            self.helper("サーバーからのペアリングリンクを貼り付けてください。"),
            self.connection(
                "connected-host-link",
                "ペアリングリンク",
                "https://app.paseo.sh/#offer=...",
            ),
            // The daemon connects after the dialog closed, so it cannot ask for the password then.
            self.password("デーモンのパスワード"),
        ]
    }

    fn helper(&self, message: &'static str) -> El {
        text(tr(self.lang, message))
            .w_full()
            .wrap()
            .font(type_scale::base())
            .color(self.t.foreground_muted)
    }

    fn connection(&self, key: &'static str, label: &'static str, placeholder: &str) -> El {
        self.field(
            tr(self.lang, label),
            self.text_input(
                tr(self.lang, label),
                placeholder,
                &self.form.connection,
                |form| &mut form.connection,
            )
            .autofocus()
            .build(self.kit)
            .key(key)
            .w_full(),
        )
    }

    fn password(&self, label: &'static str) -> El {
        let label = tr(self.lang, label);
        let hint = tr(self.lang, "任意");
        let input = self
            .text_input(label, hint, &self.form.password, |form| &mut form.password)
            .secure()
            .build(self.kit)
            .key("connected-host-password")
            .w_full();
        self.field(label, input)
    }

    fn input(
        &self,
        key: &'static str,
        label: &str,
        placeholder: &str,
        edit: &TextEdit,
        access: fn(&mut AddHostForm) -> &mut TextEdit,
    ) -> El {
        let input = self
            .text_input(label, placeholder, edit, access)
            .build(self.kit)
            .key(key)
            .w_full();
        self.field(label, input)
    }

    fn text_input(
        &self,
        label: &str,
        placeholder: &str,
        edit: &TextEdit,
        access: fn(&mut AddHostForm) -> &mut TextEdit,
    ) -> TextInput {
        TextInput::new(edit)
            .label(label)
            .placeholder(placeholder)
            .width(None)
            .text_style(type_scale::base())
            .read_only(self.pending)
            .on_edit(move |s: &mut State| access(edit_add_host(s)))
            .on_submit(|s: &mut State, _| submit_connected_host(s))
    }

    fn field(&self, label: &str, control: El) -> El {
        let label = text(label.to_owned())
            .font(type_scale::sm())
            .color(self.t.foreground_muted);
        col().w_full().gap(8.0).child(label).child(control)
    }

    fn actions(&self, connected: bool) -> El {
        let (lang, t) = (self.lang, self.t);
        let (submit, submitting) = match self.form.step {
            AddHostStep::Link => (tr(lang, "ペアリング"), tr(lang, "ペアリング中...")),
            _ => (tr_en(lang, "接続", "Connect"), tr(lang, "接続中...")),
        };
        let back = tr(lang, "キャンセル");
        row()
            .gap(8.0)
            .child(action_button(
                "connected-host-cancel",
                back,
                back,
                !self.pending,
                t.surface3,
                t.foreground,
                |s, _| open_add_host(s),
            ))
            .child(action_button(
                "connected-host-add-confirm",
                if self.pending { submitting } else { submit },
                submit,
                connected && !self.pending,
                t.accent,
                t.accent_foreground,
                |s, _| submit_connected_host(s),
            ))
    }
}
