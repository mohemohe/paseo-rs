//! The MCP Server page of a host, and the prompt about an app that signs in (upstream
//! `mcp-server/settings-page` and `mcp-server/approval-prompt`).
use super::*;
use crate::agent_usage::ago;
use crate::i18n::tr_en;
use crate::mcp_apps::{
    ConnectApp, ConnectMode, Guide, TunnelView, UrlKind, authenticated, custom_url, tunnel_view,
    url_kind,
};
use crate::state::{McpMenu, McpServerAsk, McpSheet, host_label_for};
use crate::view::{action_button, icon_button};
use paseo_protocol::{
    DaemonPermission, McpServerAuthKind, McpServerAuthPatch, McpServerConfigPatch,
    McpServerCredential, McpServerPreset, McpServerStatus, OptionalNullable, TunnelAvailability,
    TunnelProviderInfo,
};
use rune::spacer;
use rune_kit::{Dialog, Kit, Menu, MenuItem, Placement, SegmentedControl, TextInput};

const SAVE_FAILED: &str = "保存できませんでした: {0}";

/// What drawing a part of the page needs.
struct Page<'a> {
    state: &'a State,
    status: &'a McpServerStatus,
    lang: Lang,
    t: &'a Theme,
    kit: &'a Kit,
}

fn note(key: &str, message: &str, color: Color) -> El {
    text(message.to_owned())
        .key(key)
        .w_full()
        .wrap()
        .font(type_scale::sm())
        .color(color)
}

fn button(
    key: impl Into<String>,
    label: &str,
    enabled: bool,
    t: &Theme,
    press: impl Fn(&mut State) + 'static,
) -> El {
    let (fill, ink) = (t.surface3, t.foreground);
    action_button(key, label, label, enabled, fill, ink, move |s, _| press(s))
}

fn primary(
    key: &str,
    label: &str,
    enabled: bool,
    t: &Theme,
    press: impl Fn(&mut State) + 'static,
) -> El {
    let (fill, ink) = (t.accent, t.accent_foreground);
    action_button(key, label, label, enabled, fill, ink, move |s, _| press(s))
}

fn copy_button(key: String, value: &str, lang: Lang, t: &Theme) -> El {
    let label = tr(lang, "コピー");
    let value = value.to_owned();
    let copy = move |_: &mut State, tx: &mut rune::Tx| tx.copy(value.clone());
    action_button(key, label, label, true, t.surface3, t.foreground, copy)
}

/// A row, and below it why its last change failed.
fn with_error(row: El, key: &str, error: Option<String>, t: &Theme) -> El {
    let error =
        error.map(|error| message_row(format!("{key}-error"), error, t.status_danger, true));
    col()
        .key(format!("{key}-row"))
        .w_full()
        .child(row)
        .children(error)
}

fn field(label: &str, control: El, hint: Option<&str>, t: &Theme) -> El {
    let label = text(label.to_owned())
        .font(type_scale::sm())
        .color(t.foreground_muted);
    let hint = hint.map(|hint| note("mcp-field-hint", hint, t.foreground_muted));
    col()
        .w_full()
        .gap(8.)
        .child(label)
        .child(control)
        .children(hint)
}

/// A token, URL or setup shown in full with a button that copies it.
fn copy_block(key: &str, label: &str, value: &str, large: bool, lang: Lang, t: &Theme) -> El {
    let title = text(label.to_owned())
        .font(type_scale::sm())
        .color(t.foreground_muted)
        .grow(1.)
        .shrink()
        .min_w(0.)
        .truncate();
    let head = row()
        .w_full()
        .gap(8.)
        .center_y()
        .child(title)
        .child(copy_button(format!("{key}-copy"), value, lang, t));
    let mut code = type_scale::code();
    if large {
        code.size = 20.;
        code.line_height = 28.;
    }
    let value = text(value.to_owned())
        .key(key)
        .w_full()
        .wrap()
        .selectable(true)
        .font(code)
        .color(t.foreground);
    let block = col()
        .w_full()
        .px(12.)
        .py(8.)
        .radius(6.)
        .fill(t.surface1)
        .border(1., t.border)
        .child(value);
    col().w_full().gap(8.).child(head).child(block)
}

fn preset_name(preset: McpServerPreset) -> &'static str {
    match preset {
        McpServerPreset::Read => "読み取り専用",
        McpServerPreset::Orchestrate => "オーケストレーション",
        McpServerPreset::Full => "フル",
    }
}

fn preset_hint(preset: McpServerPreset) -> &'static str {
    match preset {
        McpServerPreset::Read => "ホスト、ワークスペース、エージェントを表示できます。",
        McpServerPreset::Orchestrate => "さらにエージェントを起動し、プロンプトを送信できます。",
        McpServerPreset::Full => {
            "さらにワークスペースの作成・アーカイブとスケジュールの管理ができます。"
        }
    }
}

fn preset_picker(
    key: &str,
    value: McpServerPreset,
    lang: Lang,
    t: &Theme,
    kit: &Kit,
    pick: fn(&mut State, McpServerPreset),
) -> El {
    let title = tr(lang, "アクセス");
    let labels = McpServerPreset::ALL.map(|preset| tr(lang, preset_name(preset)));
    let selected = McpServerPreset::ALL.iter().position(|item| *item == value);
    let control = SegmentedControl::new(&labels, selected)
        .fit()
        .label(title)
        .on_pick(move |s: &mut State, i, _| pick(s, McpServerPreset::ALL[i]))
        .build(kit)
        .key(key);
    field(title, control, Some(tr(lang, preset_hint(value))), t)
}

fn permission_names(permissions: &[DaemonPermission]) -> String {
    let name = |permission| match serde_json::to_value(permission) {
        Ok(serde_json::Value::String(name)) => name,
        _ => String::new(),
    };
    let names: Vec<_> = permissions.iter().map(name).collect();
    names.join(", ")
}

/// Opens or closes a menu of the page.
fn toggle_menu(state: &mut State, menu: McpMenu) {
    let page = &mut state.remote_settings.mcp;
    page.menu = (page.menu != Some(menu)).then_some(menu);
}

pub(super) fn mcp_server_page(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let root = page("settings-mcp-server", tr(lang, "MCP サーバー"), None, t);
    let placeholder = |message| remote_placeholder(tr(lang, message), t);
    if !state.settings_online() {
        return root.child(placeholder(
            "MCP サーバーを変更するには、このホストに接続してください。",
        ));
    }
    let Some(host) = state.mcp_host() else {
        let known = state.managed_host.is_none() || state.remote_settings.info.is_some();
        return root.child(placeholder(
            if known && !state.settings_supports("mcpServer") {
                "MCP サーバーを実行するには、このホストを更新してください。"
            } else {
                "読み込み中…"
            },
        ));
    };
    let status = match &host.status {
        None => return root.child(placeholder("読み込み中…")),
        Some(Err(error)) => {
            let message = trf(lang, "MCP サーバーを読み込めませんでした: {0}", &[error]);
            return root.child(note("mcp-server-failed", &message, t.status_danger).role("alert"));
        }
        Some(Ok(status)) => status,
    };
    let page = Page {
        state,
        status,
        lang,
        t,
        kit,
    };
    let root = root
        .child(page.server())
        .child(page.urls(layer))
        .children(host.manages.then(|| page.access(host.signs_in, layer)))
        .child(page.guides());
    page.sheet(host.signs_in, layer);
    root
}

impl Page<'_> {
    fn tr(&self, japanese: &'static str) -> &'static str {
        tr(self.lang, japanese)
    }

    fn idle(&self) -> bool {
        !self.state.remote_settings.mcp.pending()
    }

    fn refused(&self, these: impl Fn(&McpServerConfigPatch) -> bool) -> Option<String> {
        let error = self.state.remote_settings.mcp.refused_change(these)?;
        Some(trf(self.lang, SAVE_FAILED, &[error]))
    }

    fn changing(&self) -> Option<&McpServerConfigPatch> {
        self.state.remote_settings.mcp.changing()
    }

    fn server(&self) -> El {
        let t = self.t;
        let (label, color) = if self.status.enabled {
            (self.tr("待ち受け中"), t.status_success)
        } else {
            (tr_en(self.lang, "停止", "Stopped"), t.foreground_muted)
        };
        let badge = text(label)
            .key("mcp-server-status")
            .font(type_scale::sm())
            .color(color);
        let enabled = self
            .changing()
            .and_then(|patch| patch.enabled)
            .unwrap_or(self.status.enabled);
        let title = self.tr("MCP サーバーを有効にする");
        let press = move |s: &mut State| {
            s.configure_mcp(McpServerConfigPatch {
                enabled: Some(!enabled),
                ..Default::default()
            });
        };
        let toggle = switch("mcp-server-enabled", title, enabled, !self.idle(), t, press);
        let hint = self.tr("このホストの /mcp で Paseo のツールを HTTP 公開します");
        let control = row().gap(12.).center_y().child(badge).child(toggle);
        let line = setting_row(title, Some(hint.to_owned()), Some(control), t);
        let error = self.refused(|patch| patch.enabled.is_some());
        let rows = vec![with_error(line, "mcp-server-enabled", error, t)];
        section("mcp-server-section", self.tr("サーバー"), t).child(card(
            "mcp-server-card",
            rows,
            t,
        ))
    }

    /// Every address a client can use: the host's own, the tunnel, and the custom one.
    fn urls(&self, layer: &mut Vec<El>) -> El {
        let t = self.t;
        let mut rows = Vec::new();
        for (index, url) in self.status.mcp_urls.iter().enumerate() {
            let hint = match url_kind(self.status, url) {
                UrlKind::Local => "このコンピューター",
                UrlKind::Network => "このネットワーク",
                UrlKind::Public | UrlKind::Tunnel => continue,
            };
            let copy = copy_button(format!("mcp-url-{index}-copy"), url, self.lang, t);
            rows.push(setting_row(
                url,
                Some(self.tr(hint).to_owned()),
                Some(copy),
                t,
            ));
        }
        if rows.is_empty() {
            let message = self.tr("URL を取得するには MCP サーバーをオンにしてください");
            rows.push(message_row(
                "mcp-urls-none".into(),
                message.into(),
                t.foreground_muted,
                false,
            ));
        }
        rows.push(self.tunnel(layer));
        rows.push(self.custom_url(layer));
        section("mcp-urls-section", "URL", t).child(card("mcp-urls-card", rows, t))
    }

    fn providers(&self) -> &[TunnelProviderInfo] {
        match &self.state.remote_settings.mcp.providers {
            Some(Ok(providers)) => providers,
            _ => &[],
        }
    }

    fn tunnel(&self, layer: &mut Vec<El>) -> El {
        let (t, lang) = (self.t, self.lang);
        let named = |id: &str| {
            let provider = self.providers().iter().find(|provider| provider.id == id);
            provider.map_or_else(|| id.to_owned(), |provider| provider.label.clone())
        };
        let mut view = tunnel_view(self.status);
        // From the moment a provider is chosen, the row shows the tunnel connecting.
        let chosen = self.changing().map(|patch| &patch.tunnel_provider_id);
        if chosen.is_some_and(|id| matches!(id, OptionalNullable::Value(_)))
            && matches!(view, TunnelView::None { .. } | TunnelView::Failed { .. })
        {
            view = TunnelView::Connecting {
                url: None,
                reconnecting: false,
            };
        }
        let mut title = self.tr("トンネル");
        let mut failure = None;
        let hint = match view {
            TunnelView::None {
                requires_auth: true,
            } => self
                .tr("トンネルを使うには Bearer トークンか OAuth をオンにしてください")
                .to_owned(),
            TunnelView::None { .. } => self
                .tr("クラウド上のクライアント用の公開 HTTPS URL")
                .to_owned(),
            TunnelView::Waiting { provider } => trf(
                lang,
                "{0} · MCP サーバーをオンにすると開きます",
                &[&named(provider)],
            ),
            TunnelView::Connecting { reconnecting, .. } => self
                .tr(if reconnecting {
                    "再接続中..."
                } else {
                    "接続中..."
                })
                .to_owned(),
            TunnelView::Ready {
                provider,
                ephemeral: true,
                ..
            } => trf(lang, "{0} · 再起動すると変わります", &[&named(provider)]),
            TunnelView::Ready { provider, .. } => named(provider),
            TunnelView::Failed { error, .. } => {
                failure = error.map(str::to_owned);
                self.tr("トンネルを開けませんでした").to_owned()
            }
        };
        let control = match view {
            TunnelView::None { requires_auth } => self.add_tunnel(requires_auth, layer),
            _ => {
                let copy = match view {
                    TunnelView::Ready { url, .. } => {
                        Some(copy_button("mcp-tunnel-copy".into(), url, lang, t))
                    }
                    TunnelView::Failed { provider, .. } => {
                        let provider = provider.to_owned();
                        let retry = move |s: &mut State| set_tunnel(s, Some(provider.clone()));
                        let label = self.tr("再試行");
                        Some(button("mcp-tunnel-retry", label, self.idle(), t, retry))
                    }
                    _ => None,
                };
                let stop = MenuItem::new(self.tr("トンネルを停止"))
                    .key("mcp-tunnel-stop")
                    .on_select(|s: &mut State| set_tunnel(s, None));
                let label = self.tr("トンネルの操作");
                let menu = self.row_menu(McpMenu::Tunnel, "mcp-tunnel-menu", label, [stop], layer);
                row().gap(8.).center_y().children(copy).child(menu)
            }
        };
        if let TunnelView::Ready { url, .. } | TunnelView::Connecting { url: Some(url), .. } = view
        {
            title = url;
        }
        let refused = self.refused(|patch| !patch.tunnel_provider_id.is_missing());
        let line = setting_row(title, Some(hint), Some(control), t);
        with_error(line, "mcp-tunnel", refused.or(failure), t)
    }

    /// The tunnel providers. One that cannot run on the host is listed with the reason.
    fn add_tunnel(&self, requires_auth: bool, layer: &mut Vec<El>) -> El {
        let label = self.tr("トンネルを追加");
        let enabled = !requires_auth && self.idle();
        let toggle = |s: &mut State| toggle_menu(s, McpMenu::AddTunnel);
        let trigger = button("mcp-tunnel-add", label, enabled, self.t, toggle);
        let open = enabled && self.state.remote_settings.mcp.menu == Some(McpMenu::AddTunnel);
        let mut menu = Menu::new("mcp-tunnel-providers")
            .label(label)
            .trigger(trigger)
            .open(open)
            .placement(Placement::BottomEnd)
            .min_width(280.)
            .max_width(360.);
        let plain = |message: &'static str| MenuItem::new(self.tr(message)).disabled(true);
        match &self.state.remote_settings.mcp.providers {
            None => menu = menu.item(plain("トンネルプロバイダーを確認中...")),
            Some(Err(error)) => {
                let retry = MenuItem::new(self.tr("再試行"))
                    .key("mcp-tunnel-providers-retry")
                    .description(error.clone())
                    .on_select(State::fetch_tunnel_providers);
                menu = menu.item(retry);
            }
            Some(Ok(providers)) if providers.is_empty() => {
                menu = menu.item(plain("利用可能なトンネルプロバイダーがありません。"));
            }
            Some(Ok(providers)) => {
                for provider in providers {
                    menu = menu.item(self.provider_item(provider));
                }
            }
        }
        menu.on_close(|s: &mut State| s.remote_settings.mcp.menu = None)
            .build(self.kit, layer)
    }

    fn provider_item(&self, provider: &TunnelProviderInfo) -> MenuItem {
        let item = MenuItem::new(provider.label.clone())
            .key(format!("mcp-tunnel-provider-{}", provider.id));
        match &provider.availability {
            TunnelAvailability::Available { detail } => {
                let id = provider.id.clone();
                let item = match provider.description.as_ref().or(detail.as_ref()) {
                    Some(description) => item.description(description.clone()),
                    None => item,
                };
                item.on_select(move |s: &mut State| set_tunnel(s, Some(id.clone())))
            }
            TunnelAvailability::Unavailable {
                reason, fix_hint, ..
            } => {
                let lines = [Some(reason), fix_hint.as_ref()];
                let lines: Vec<_> = lines.into_iter().flatten().map(String::as_str).collect();
                item.badge(self.tr("利用不可"))
                    .description(lines.join("\n"))
                    .disabled(true)
            }
        }
    }

    fn row_menu(
        &self,
        menu: McpMenu,
        key: &str,
        label: &str,
        items: impl IntoIterator<Item = MenuItem>,
        layer: &mut Vec<El>,
    ) -> El {
        let t = self.t;
        let open = self.idle() && self.state.remote_settings.mcp.menu == Some(menu);
        let ink = t.foreground_muted;
        let mut trigger = icon_button(key, &icons::ELLIPSIS, label, 28., 16., ink, t)
            .expanded(open)
            .disabled(!self.idle());
        if self.idle() {
            trigger = trigger.on_press(move |s: &mut State| toggle_menu(s, menu));
        }
        let list = Menu::new(format!("{key}-list"))
            .label(label)
            .trigger(trigger)
            .open(open)
            .placement(Placement::BottomEnd)
            .min_width(200.)
            .max_width(320.);
        items
            .into_iter()
            .fold(list, Menu::item)
            .on_close(|s: &mut State| s.remote_settings.mcp.menu = None)
            .build(self.kit, layer)
    }

    /// The owner's own address in front of this host.
    fn custom_url(&self, layer: &mut Vec<El>) -> El {
        let t = self.t;
        let edit = |s: &mut State| s.open_mcp_sheet(McpSheet::CustomUrl);
        let title = self.tr("カスタム URL");
        let Some(saved) = self.status.public_url.as_option() else {
            let label = self.tr("カスタム URL を追加");
            let hint = self.tr(CUSTOM_URL_HINT).to_owned();
            let add = button("mcp-custom-url-add", label, self.idle(), t, edit);
            return setting_row(title, Some(hint), Some(add), t);
        };
        // While the server is off there is no MCP URL yet, only the address that was saved.
        let url = custom_url(self.status);
        let copy = url.map(|url| copy_button("mcp-custom-url-copy".into(), url, self.lang, t));
        let items = [
            MenuItem::new(self.tr("編集"))
                .key("mcp-custom-url-edit")
                .on_select(edit),
            MenuItem::new(self.tr("削除"))
                .key("mcp-custom-url-remove")
                .on_select(|s: &mut State| set_custom_url(s, None)),
        ];
        let label = self.tr("カスタム URL の操作");
        let menu = self.row_menu(
            McpMenu::CustomUrl,
            "mcp-custom-url-menu",
            label,
            items,
            layer,
        );
        let control = row().gap(8.).center_y().children(copy).child(menu);
        let line = setting_row(url.unwrap_or(saved), Some(title.into()), Some(control), t);
        let error = match self.state.remote_settings.mcp.sheet {
            // The sheet shows it.
            Some(McpSheet::CustomUrl) => None,
            _ => self.refused(|patch| !patch.public_url.is_missing()),
        };
        with_error(line, "mcp-custom-url", error, t)
    }

    /// How apps prove who they are, and the tokens and sign-ins that reach the server.
    fn access(&self, signs_in: bool, layer: &mut Vec<El>) -> El {
        let t = self.t;
        let mut parts = vec![card(
            "mcp-auth-card",
            self.auth_switches(signs_in, layer),
            t,
        )];
        if !authenticated(self.status) {
            parts.push(
                col()
                    .key("mcp-no-auth")
                    .w_full()
                    .gap(4.)
                    .child(note(
                        "mcp-no-auth-title",
                        self.tr("Bearer トークンと OAuth はオフです"),
                        t.status_warning,
                    ))
                    .child(note(
                        "mcp-no-auth-text",
                        self.tr("MCP URL に到達できるすべてのクライアントに、下の既定のアクセス権が与えられます。どちらかをオンに戻すと、ここに表示されているトークンとサインインが再び適用されます。"),
                        t.foreground_muted,
                    )),
            );
            parts.push(card(
                "mcp-default-access-card",
                vec![self.default_access(layer)],
                t,
            ));
        }
        parts.extend(self.grants());
        section("mcp-auth-section", self.tr("認証"), t)
            .child(col().w_full().gap(12.).children(parts))
    }

    fn auth_switches(&self, signs_in: bool, layer: &mut Vec<El>) -> Vec<El> {
        let t = self.t;
        let auth = &self.status.auth;
        let changing = self.changing().and_then(|patch| patch.auth.as_ref());
        let bearer = changing
            .and_then(|auth| auth.bearer_tokens)
            .unwrap_or(auth.bearer_tokens);
        let oauth = changing
            .and_then(|auth| auth.oauth)
            .unwrap_or(auth.oauth == Some(true));
        // The server refuses to turn off the last way in while a tunnel is configured.
        let last = self.status.tunnel.as_option().is_some() && bearer != oauth;
        let hint = |locked: bool, hint: &'static str| {
            Some(
                self.tr(if locked {
                    "トンネルの設定中は必須です。先にもう一方をオンにするか、トンネルを停止してください。"
                } else {
                    hint
                })
                .to_owned(),
            )
        };
        let title = self.tr("Bearer トークン");
        let locked = last && bearer;
        let toggle = switch(
            "mcp-auth-bearer",
            title,
            bearer,
            locked || !self.idle(),
            t,
            move |s| {
                set_auth(
                    s,
                    McpServerAuthPatch {
                        bearer_tokens: Some(!bearer),
                        ..Default::default()
                    },
                )
            },
        );
        let hint_text = hint(
            locked,
            "トークンを渡すクライアント用（Claude Code、Codex、Cursor など）",
        );
        let error = self.refused(|patch| {
            let auth = patch.auth.as_ref();
            auth.is_some_and(|auth| auth.bearer_tokens.is_some())
        });
        let line = setting_row(title, hint_text, Some(toggle), t);
        let mut rows = vec![with_error(line, "mcp-auth-bearer", error, t)];
        if !signs_in {
            return rows;
        }
        let locked = last && oauth;
        let toggle = switch(
            "mcp-auth-oauth",
            "OAuth",
            oauth,
            locked || !self.idle(),
            t,
            move |s| {
                set_auth(
                    s,
                    McpServerAuthPatch {
                        oauth: Some(!oauth),
                        ..Default::default()
                    },
                )
            },
        );
        let menu = (auth.oauth == Some(true)).then(|| {
            let code = MenuItem::new(self.tr("承認コードを作成"))
                .key("mcp-create-code")
                .description(self.tr("ブラウザーのページから 1 回のサインインを承認します"))
                .on_select(|s: &mut State| s.open_mcp_sheet(McpSheet::Code));
            let label = self.tr("OAuth の操作");
            self.row_menu(McpMenu::SignIn, "mcp-oauth-menu", label, [code], layer)
        });
        let hint_text = hint(
            locked,
            "サインインするクライアント用（Claude、ChatGPT など）",
        );
        let error = self.refused(|patch| {
            let auth = patch.auth.as_ref();
            auth.is_some_and(|auth| auth.oauth.is_some())
        });
        let control = row().gap(8.).center_y().children(menu).child(toggle);
        let line = setting_row("OAuth", hint_text, Some(control), t);
        rows.push(with_error(line, "mcp-auth-oauth", error, t));
        rows
    }

    /// What every client may do while neither tokens nor sign-in is on.
    fn default_access(&self, layer: &mut Vec<El>) -> El {
        let t = self.t;
        let granted = self
            .changing()
            .and_then(|patch| patch.auth.as_ref()?.default_permissions.as_ref())
            .unwrap_or(&self.status.auth.default_permissions);
        let preset = McpServerPreset::matching(granted);
        let (value, hint) = match preset {
            Some(preset) => (preset_name(preset), self.tr(preset_hint(preset)).to_owned()),
            None if granted.is_empty() => (
                "なし（ツールなし）",
                self.tr("アクセスレベルを選ぶまでツールは公開されません")
                    .to_owned(),
            ),
            None => ("カスタム", permission_names(granted)),
        };
        let title = self.tr("デフォルトアクセス");
        let value = self.tr(value);
        let enabled = self.idle();
        let open = enabled && self.state.remote_settings.mcp.menu == Some(McpMenu::DefaultAccess);
        let trigger = action_button(
            "mcp-default-access",
            value,
            format!("{title}: {value}"),
            enabled,
            t.surface3,
            t.foreground,
            |s, _| toggle_menu(s, McpMenu::DefaultAccess),
        )
        .expanded(open);
        let item = |name: &'static str, checked: bool, preset: Option<McpServerPreset>| {
            MenuItem::new(self.tr(name))
                .key(format!("mcp-default-access-{preset:?}").to_lowercase())
                .checked(checked)
                .on_select(move |s: &mut State| {
                    let permissions = preset.map_or(&[][..], McpServerPreset::permissions);
                    set_auth(
                        s,
                        McpServerAuthPatch {
                            default_permissions: Some(permissions.to_vec()),
                            ..Default::default()
                        },
                    );
                })
        };
        let list = Menu::new("mcp-default-access-menu")
            .label(title)
            .trigger(trigger)
            .open(open)
            .placement(Placement::BottomEnd)
            .min_width(220.)
            .item(item("なし（ツールなし）", granted.is_empty(), None));
        let menu = McpServerPreset::ALL
            .into_iter()
            .fold(list, |list, choice| {
                let checked = preset == Some(choice);
                list.item(item(preset_name(choice), checked, Some(choice)))
            })
            .on_close(|s: &mut State| s.remote_settings.mcp.menu = None)
            .build(self.kit, layer);
        let error = self.refused(|patch| {
            let auth = patch.auth.as_ref();
            auth.is_some_and(|auth| auth.default_permissions.is_some())
        });
        let line = setting_row(title, Some(hint), Some(menu), t);
        with_error(line, "mcp-default-access", error, t)
    }

    /// The sign-ins that wait, and the tokens and sign-ins that can reach the server.
    fn grants(&self) -> Vec<El> {
        let t = self.t;
        let mut parts = Vec::new();
        let access = match self.state.mcp_host().and_then(|host| host.access.as_ref()) {
            Some(Ok(access)) => access,
            Some(Err(error)) => {
                let message = trf(
                    self.lang,
                    "トークンとサインインを読み込めませんでした: {0}",
                    &[error],
                );
                return vec![note("mcp-access-error", &message, t.status_danger).role("alert")];
            }
            None => {
                let message = self.tr("読み込み中…");
                return vec![note("mcp-access-loading", message, t.foreground_muted)];
            }
        };
        if self.status.auth.bearer_tokens {
            let label = self.tr("トークンを作成");
            let hint = self.tr("1 つのアプリやスクリプト用。それぞれ独自のアクセス権を持ちます");
            let create = button("mcp-create-token", label, self.idle(), t, |s| {
                s.open_mcp_sheet(McpSheet::Token)
            });
            let line = setting_row(label, Some(hint.to_owned()), Some(create), t);
            parts.push(card("mcp-token-card", vec![line], t));
        }
        let approvals = access.approvals.as_deref().unwrap_or_default();
        if !approvals.is_empty() {
            let mut rows = vec![message_row(
                "mcp-approvals-title".into(),
                self.tr("承認待ち").into(),
                t.foreground_muted,
                false,
            )];
            rows.extend(approvals.iter().map(|item| {
                let hint = trf(
                    self.lang,
                    "戻り先 {0} · コード {1}",
                    &[&item.redirect_host, &item.verification_code],
                );
                let id = item.id.clone();
                let key = format!("mcp-review-{id}");
                let review = move |s: &mut State| s.review_mcp_sign_in(id.clone());
                let review = button(key, tr_en(self.lang, "確認", "Review"), true, t, review);
                setting_row(&item.client_name, Some(hint), Some(review), t)
            }));
            parts.push(card("mcp-approvals", rows, t));
        }
        // They stay listed while both are off, so that the owner can still revoke them.
        if !access.credentials.is_empty() {
            let rows = access.credentials.iter().map(|item| self.credential(item));
            parts.push(card("mcp-credentials", rows.collect(), t));
        } else if authenticated(self.status) {
            let message = self.tr("トークンとサインインはまだありません。").to_owned();
            let line = message_row(
                "mcp-no-credentials".into(),
                message,
                t.foreground_muted,
                false,
            );
            parts.push(card("mcp-credentials", vec![line], t));
        }
        parts
    }

    fn credential(&self, item: &McpServerCredential) -> El {
        let (t, lang) = (self.t, self.lang);
        let mut about = Vec::new();
        if item.auth_kind == Some(McpServerAuthKind::Oauth) {
            about.push(self.tr("サインイン済み").to_owned());
            about.extend(item.redirect_host.clone().into_option());
        }
        about.push(match McpServerPreset::matching(&item.permissions) {
            Some(preset) => self.tr(preset_name(preset)).to_owned(),
            None => permission_names(&item.permissions),
        });
        let now = self.state.access_now_ms();
        let used = item.last_used_at.as_option();
        about.push(match used.and_then(|at| ago(at, now, lang)) {
            Some(time) => trf(lang, "最終使用: {0}", &[&time]),
            None => self.tr("未使用").to_owned(),
        });
        let key = format!("mcp-credential-{}", item.id);
        let label = self.tr("取り消す");
        let sheet = McpSheet::Revoke {
            id: item.id.clone(),
            label: item.label.clone(),
        };
        let revoke = action_button(
            format!("{key}-revoke"),
            label,
            format!("{label} {}", item.label),
            self.idle(),
            t.surface3,
            t.foreground,
            move |s, _| s.open_mcp_sheet(sheet.clone()),
        );
        let page = &self.state.remote_settings.mcp;
        let error = page
            .failure(|ask| matches!(ask, McpServerAsk::Revoke(id) if *id == item.id))
            .map(|error| trf(lang, "取り消せませんでした: {0}", &[error]));
        let line = setting_row(&item.label, Some(about.join(" · ")), Some(revoke), t);
        with_error(line, &key, error, t)
    }

    fn guides(&self) -> El {
        let t = self.t;
        let line = if self.status.mcp_urls.is_empty() {
            message_row(
                "mcp-guides-none".into(),
                self.tr("セットアップ手順を見るには MCP サーバーをオンにしてください")
                    .into(),
                t.foreground_muted,
                false,
            )
        } else {
            let label = self.tr("クライアントを接続");
            let hint = self.tr("Claude、ChatGPT、Claude Code、Codex、Cursor などの手順");
            let open = button("mcp-connect", self.tr("手順を表示"), true, t, |s| {
                s.open_mcp_sheet(McpSheet::Connect(None))
            });
            setting_row(label, Some(hint.to_owned()), Some(open), t)
        };
        section("mcp-guides-section", self.tr("セットアップガイド"), t).child(card(
            "mcp-guides-card",
            vec![line],
            t,
        ))
    }

    fn sheet(&self, signs_in: bool, layer: &mut Vec<El>) {
        let (t, lang) = (self.t, self.lang);
        let form = &self.state.remote_settings.mcp;
        let Some(sheet) = &form.sheet else {
            return;
        };
        let cancel = |label| button("mcp-sheet-cancel", label, true, t, State::close_mcp_sheet);
        let footer = |start: Option<El>, end: Option<El>| {
            row()
                .w_full()
                .gap(8.)
                .children(start)
                .child(spacer())
                .children(end)
        };
        let close = self.tr("閉じる");
        let (title, width, body, footer) = match sheet {
            McpSheet::CustomUrl => {
                let label = self.tr("カスタム URL");
                let input = TextInput::new(&form.url)
                    .label(label)
                    .placeholder("https://mcp.example.com")
                    .width(None)
                    .text_style(type_scale::base())
                    .read_only(form.pending())
                    .on_edit(|s: &mut State| &mut s.remote_settings.mcp.url)
                    .on_submit(|s: &mut State, _| save_custom_url(s))
                    .build(self.kit)
                    .key("mcp-custom-url-input")
                    .w_full();
                let error = self
                    .refused(|patch| !patch.public_url.is_missing())
                    .map(|error| note("mcp-custom-url-error", &error, t.status_danger));
                let mut body = vec![field(label, input, Some(self.tr(CUSTOM_URL_HINT)), t)];
                body.extend(error.map(|error| error.role("alert")));
                let save = self.tr("保存");
                let save = primary("mcp-custom-url-save", save, self.idle(), t, save_custom_url);
                let cancel = cancel(self.tr("キャンセル"));
                (
                    label.to_owned(),
                    440.,
                    body,
                    footer(Some(cancel), Some(save)),
                )
            }
            McpSheet::Token => (
                self.tr("トークンを作成").to_owned(),
                480.,
                self.creator(false),
                footer(None, Some(cancel(close))),
            ),
            McpSheet::Code => {
                let mut body = vec![note(
                    "mcp-code-hint",
                    self.tr("サインインページの Enter an approval code でコードを入力してください。コードは 1 回だけ使え、10 分で期限切れになります。"),
                    t.foreground_muted,
                )];
                body.extend(self.creator(true));
                let title = self.tr("承認コードを作成").to_owned();
                (title, 480., body, footer(None, Some(cancel(close))))
            }
            McpSheet::Revoke { id, label } => {
                let message = trf(lang, "{0} はすぐにアクセスを失います。", &[label]);
                let body = vec![note("mcp-revoke-message", &message, t.foreground)];
                let id = id.clone();
                let action = self.tr("取り消す");
                let (fill, ink) = (t.destructive, Color::WHITE);
                let revoke = action_button(
                    "mcp-revoke-confirm",
                    action,
                    action,
                    self.idle(),
                    fill,
                    ink,
                    move |s, _| {
                        let id = id.clone();
                        s.close_mcp_sheet();
                        s.ask_mcp(McpServerAsk::Revoke(id));
                    },
                );
                let title = trf(lang, "{0} のアクセスを取り消しますか？", &[label]);
                let cancel = cancel(self.tr("キャンセル"));
                (title, 440., body, footer(Some(cancel), Some(revoke)))
            }
            McpSheet::Connect(None) => {
                let rows = ConnectApp::ALL.map(|app| self.app_row(app)).into();
                let body = vec![card("mcp-connect-apps", rows, t)];
                let title = self.tr("クライアントを接続").to_owned();
                (title, 520., body, footer(None, Some(cancel(close))))
            }
            McpSheet::Connect(Some(app)) => {
                let back = button("mcp-connect-back", self.tr("戻る"), true, t, |s| {
                    s.open_mcp_sheet(McpSheet::Connect(None))
                });
                let (body, open) = self.steps(*app, signs_in);
                let title = self.tr(app.name()).to_owned();
                let end = open.unwrap_or_else(|| cancel(close));
                (title, 520., body, footer(Some(back), Some(end)))
            }
        };
        Dialog::new("mcp-server-dialog", title)
            .open(true)
            .width(width)
            .fit()
            .child(col().w_full().padding(20.).gap(16.).children(body))
            .footer(footer)
            .on_close(State::close_mcp_sheet)
            .build(self.kit, layer);
    }

    /// Creates a token, or a code that approves one sign-in. Either shows once.
    fn creator(&self, code: bool) -> Vec<El> {
        let (t, lang) = (self.t, self.lang);
        let form = &self.state.remote_settings.mcp;
        if let Some(secret) = &form.secret {
            let label = if code {
                self.tr(preset_name(form.preset)).to_owned()
            } else {
                form.name.text.trim().to_owned()
            };
            let block = copy_block("mcp-secret", &label, secret, code, lang, t);
            let warning = (!code).then(|| {
                note(
                    "mcp-secret-once",
                    self.tr("今すぐこのトークンをコピーしてください。Paseo はフィンガープリントのみを保存するため、再表示できません。"),
                    t.status_warning,
                )
            });
            return std::iter::once(block).chain(warning).collect();
        }
        let mut parts = Vec::new();
        if !code {
            let label = self.tr("名前");
            let name = TextInput::new(&form.name)
                .label(label)
                .placeholder(self.tr("マイアプリ"))
                .width(None)
                .text_style(type_scale::base())
                .read_only(form.pending())
                .on_edit(|s: &mut State| &mut s.remote_settings.mcp.name)
                .on_submit(|s: &mut State, _| s.create_mcp_secret())
                .build(self.kit)
                .key("mcp-token-name")
                .w_full();
            parts.push(field(label, name, None, t));
        }
        parts.push(preset_picker(
            "mcp-token-preset",
            form.preset,
            lang,
            t,
            self.kit,
            |s, preset| s.remote_settings.mcp.preset = preset,
        ));
        let (label, failed) = if code {
            ("コードを作成", "コードを作成できませんでした: {0}")
        } else {
            ("トークンを作成", "トークンを作成できませんでした: {0}")
        };
        let created = |ask: &McpServerAsk| {
            matches!(
                ask,
                McpServerAsk::CreateToken(..) | McpServerAsk::CreateCode(_)
            )
        };
        parts.extend(form.failure(created).map(|error| {
            note(
                "mcp-secret-error",
                &trf(lang, failed, &[error]),
                t.status_danger,
            )
            .role("alert")
        }));
        let create = primary("mcp-secret-create", self.tr(label), self.idle(), t, |s| {
            s.create_mcp_secret()
        });
        parts.push(row().w_full().child(create));
        parts
    }

    fn app_row(&self, app: ConnectApp) -> El {
        let t = self.t;
        let name = self.tr(app.name());
        row()
            .key(format!("mcp-connect-{}", app.slug()))
            .role("button")
            .label(name)
            .focusable(true)
            .w_full()
            .px(16.)
            .py(12.)
            .gap(12.)
            .center_y()
            .hover_fill(t.surface_hover)
            .child(icon(app.icon(), 16.).color(t.foreground))
            .child(
                text(name)
                    .font(type_scale::base())
                    .color(t.foreground)
                    .grow(1.)
                    .shrink()
                    .min_w(0.)
                    .truncate(),
            )
            .child(icon(&icons::CHEVRON_RIGHT, 16.).color(t.foreground_muted))
            .on_press(move |s: &mut State| s.open_mcp_sheet(McpSheet::Connect(Some(app))))
    }

    /// The steps that connect `app`, and the button that opens it.
    fn steps(&self, app: ConnectApp, signs_in: bool) -> (Vec<El>, Option<El>) {
        let (t, lang) = (self.t, self.lang);
        let name = self.tr(app.name());
        let notice = |key: &str, message: String| {
            let line = note(key, &message, t.status_warning);
            (vec![line], None)
        };
        let (url, mode) = match app.guide(self.status, signs_in) {
            Guide::Ready { url, mode } => (url, mode),
            Guide::NoUrl => {
                let message = "URL を取得するには MCP サーバーをオンにしてください";
                return notice("mcp-connect-no-url", self.tr(message).to_owned());
            }
            Guide::NeedsPublic => {
                let message = "{0} はインターネットから接続します。先にトンネルかカスタム URL を追加してください。";
                return notice("mcp-connect-needs-public", trf(lang, message, &[name]));
            }
            Guide::NeedsSignIn => {
                let message = "{0} はトークンを送れません。先に OAuth をオンにしてください。";
                return notice("mcp-connect-needs-sign-in", trf(lang, message, &[name]));
            }
            Guide::NeedsHostUpdate => {
                let message = "{0} がサインインできるように、このホストを更新してください。";
                return notice("mcp-connect-needs-update", trf(lang, message, &[name]));
            }
        };
        let mut body = Vec::new();
        if mode == ConnectMode::Open {
            body.push(note(
                "mcp-connect-open-notice",
                self.tr("Bearer トークンと OAuth はオフです。この URL に到達できる誰もが既定のアクセス権を得ます。"),
                t.status_warning,
            ));
        }
        let steps = self.tr(app.steps(mode)).lines().enumerate();
        body.push(col().w_full().gap(8.).children(steps.map(|(index, step)| {
            let number = text(format!("{}.", index + 1))
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .min_w(16.);
            let step = text(step.to_owned())
                .font(type_scale::sm())
                .color(t.foreground)
                .grow(1.)
                .shrink()
                .min_w(0.)
                .wrap();
            row().w_full().gap(8.).child(number).child(step)
        })));
        if mode == ConnectMode::Token {
            body.extend(self.creator(false));
        }
        body.push(copy_block(
            "mcp-connect-url",
            "MCP URL",
            &url,
            false,
            lang,
            t,
        ));
        let token = self.state.remote_settings.mcp.secret.as_deref();
        if let Some(snippet) = app.snippet(&url, mode, token) {
            let label = if app == ConnectApp::Grok {
                "メッセージ"
            } else {
                "セットアップ"
            };
            body.push(copy_block(
                "mcp-connect-snippet",
                self.tr(label),
                &snippet,
                false,
                lang,
                t,
            ));
        }
        let link = |key: &str, label: String, fill, ink, url: String| {
            action_button(key, label.clone(), label, true, fill, ink, move |s, tx| {
                crate::sidebar_actions::open_plugin_link(s, tx, &url)
            })
        };
        if let Some(docs) = app.docs() {
            let label = trf(lang, "{0} の MCP ドキュメント", &[name]);
            let (fill, ink) = (t.surface3, t.foreground);
            let docs = link("mcp-connect-docs", label, fill, ink, docs.to_owned());
            body.push(row().w_full().child(docs));
        }
        let open = app.open(&url).map(|url| {
            let label = trf(lang, "{0} を開く", &[name]);
            let (fill, ink) = (t.accent, t.accent_foreground);
            link("mcp-connect-open", label, fill, ink, url)
        });
        (body, open)
    }
}

const CUSTOM_URL_HINT: &str = "このホストに転送する独自の HTTPS アドレス（リバースプロキシなど）";

fn nullable(value: Option<String>) -> OptionalNullable<String> {
    value.map_or(OptionalNullable::Null, OptionalNullable::Value)
}

fn set_tunnel(state: &mut State, provider: Option<String>) {
    state.configure_mcp(McpServerConfigPatch {
        tunnel_provider_id: nullable(provider),
        ..Default::default()
    });
}

fn set_custom_url(state: &mut State, url: Option<String>) {
    state.configure_mcp(McpServerConfigPatch {
        public_url: nullable(url),
        ..Default::default()
    });
}

fn save_custom_url(state: &mut State) {
    let url = state.remote_settings.mcp.url.text.trim();
    let url = (!url.is_empty()).then(|| url.to_owned());
    set_custom_url(state, url);
}

fn set_auth(state: &mut State, auth: McpServerAuthPatch) {
    state.configure_mcp(McpServerConfigPatch {
        auth: Some(auth),
        ..Default::default()
    });
}

/// Asks the owner about an app's sign-in, on any page and for any connected host. Closing it
/// decides nothing: settings keeps the sign-in listed until it expires.
pub(in crate::view) fn approval_prompt(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let Some((server_id, item)) = state.mcp_prompt() else {
        return;
    };
    let lang = state.settings.lang();
    let decision = state.mcp_decision(&item.id);
    let preset = decision.map_or(McpServerPreset::Read, |decision| decision.preset);
    let idle = !decision.is_some_and(|decision| decision.pending());
    let host = host_label_for(state, server_id);
    let description = trf(
        lang,
        "{0} が {1} で Paseo のツールを使おうとしています。",
        &[&item.client_name, &host],
    );
    let returns = setting_row(
        tr(lang, "戻り先"),
        None,
        Some(value_text(
            "mcp-approval-redirect",
            item.redirect_host.clone(),
            t,
        )),
        t,
    );
    let mut code = type_scale::code();
    code.size = 24.;
    code.line_height = 32.;
    let code = col()
        .w_full()
        .gap(4.)
        .center()
        .child(
            text(item.verification_code.clone())
                .key("mcp-approval-code")
                .font(code)
                .color(t.foreground),
        )
        .child(
            text(tr(
                lang,
                "サインインページに同じコードが表示されている場合のみ承認してください。",
            ))
            .font(type_scale::sm())
            .color(t.foreground_muted)
            .wrap(),
        );
    let error = decision
        .and_then(|decision| decision.error.as_ref())
        .map(|error| {
            let message = trf(lang, "サインインに応答できませんでした: {0}", &[error]);
            note("mcp-approval-error", &message, t.status_danger).role("alert")
        });
    let picker = preset_picker(
        "mcp-approval-preset",
        preset,
        lang,
        t,
        kit,
        State::edit_mcp_decision,
    );
    let body = col()
        .w_full()
        .padding(20.)
        .gap(16.)
        .child(
            text(description)
                .key("mcp-approval-description")
                .font(type_scale::base())
                .color(t.foreground)
                .w_full()
                .wrap(),
        )
        .child(card("mcp-approval-card", vec![returns], t))
        .child(code)
        .child(picker)
        .children(error);
    let deny = button("mcp-approval-deny", tr(lang, "拒否"), idle, t, |s| {
        s.decide_mcp_sign_in(false)
    });
    let approve = primary("mcp-approval-approve", tr(lang, "承認"), idle, t, |s| {
        s.decide_mcp_sign_in(true)
    });
    let footer = row()
        .w_full()
        .gap(8.)
        .child(deny)
        .child(spacer())
        .child(approve);
    Dialog::new("mcp-approval", tr(lang, "サインインを承認"))
        .open(true)
        .width(480.)
        .fit()
        .child(body)
        .footer(footer)
        .on_close(State::dismiss_mcp_prompt)
        .build(kit, layer);
}
