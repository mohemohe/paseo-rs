//! What the MCP Server page says about a host's addresses, and the apps it explains how to connect
//! (upstream `mcp-server/presentation.ts` and `mcp-server/connect-apps.ts`).
use paseo_protocol::{McpServerStatus, TunnelStability, TunnelState};
use rune::Icon;
use serde_json::json;
use url::Url;

use crate::icons;

/// Which of the owner's addresses an MCP URL is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UrlKind {
    Public,
    Tunnel,
    Network,
    Local,
}

fn same_origin(url: &str, base: Option<&String>) -> bool {
    let origin = |url: &str| Url::parse(url).map(|url| url.origin());
    base.is_some_and(|base| matches!((origin(url), origin(base)), (Ok(a), Ok(b)) if a == b))
}

fn tunnel_url(status: &McpServerStatus) -> Option<&String> {
    status.tunnel.as_option()?.url.as_option()
}

/// The host's own address. The host lists the most public URL first and this one last.
fn local_url(status: &McpServerStatus) -> Option<&String> {
    status.mcp_urls.iter().rev().find(|url| {
        !same_origin(url, status.public_url.as_option()) && !same_origin(url, tunnel_url(status))
    })
}

pub(crate) fn url_kind(status: &McpServerStatus, url: &String) -> UrlKind {
    if same_origin(url, status.public_url.as_option()) {
        UrlKind::Public
    } else if same_origin(url, tunnel_url(status)) {
        UrlKind::Tunnel
    } else if local_url(status) == Some(url) {
        UrlKind::Local
    } else {
        UrlKind::Network
    }
}

/// The MCP URL behind the owner's custom URL, listed while the server is on.
pub(crate) fn custom_url(status: &McpServerStatus) -> Option<&String> {
    let public = |url: &&String| url_kind(status, url) == UrlKind::Public;
    status.mcp_urls.iter().find(public)
}

/// What the tunnel row shows. The server reopens a tunnel the host closed, so a closed tunnel
/// without an error is still connecting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TunnelView<'a> {
    None {
        requires_auth: bool,
    },
    Waiting {
        provider: &'a str,
    },
    Connecting {
        url: Option<&'a str>,
        reconnecting: bool,
    },
    Ready {
        provider: &'a str,
        url: &'a str,
        ephemeral: bool,
    },
    Failed {
        provider: &'a str,
        error: Option<&'a str>,
    },
}

/// Whether tokens or sign-in is on. With neither, every client gets the default access.
pub(crate) fn authenticated(status: &McpServerStatus) -> bool {
    status.auth.bearer_tokens || status.auth.oauth == Some(true)
}

pub(crate) fn tunnel_view(status: &McpServerStatus) -> TunnelView<'_> {
    let Some(tunnel) = status.tunnel.as_option() else {
        return TunnelView::None {
            requires_auth: !authenticated(status),
        };
    };
    let provider = tunnel.provider_id.as_str();
    if !status.enabled {
        return TunnelView::Waiting { provider };
    }
    let error = tunnel.error.as_option();
    if tunnel.state == TunnelState::Error
        || (tunnel.state == TunnelState::Closed && error.is_some())
    {
        let error = error.or(tunnel.detail.as_option()).map(String::as_str);
        return TunnelView::Failed { provider, error };
    }
    // The tunnel's address can also be the owner's custom URL.
    let own = |url: &&String| same_origin(url, tunnel.url.as_option());
    let url = status.mcp_urls.iter().find(own).map(String::as_str);
    match url {
        Some(url) if tunnel.state == TunnelState::Ready => TunnelView::Ready {
            provider,
            url,
            ephemeral: tunnel.stability.as_option() == Some(&TunnelStability::Ephemeral),
        },
        url => TunnelView::Connecting {
            url,
            reconnecting: tunnel.state == TunnelState::Reconnecting,
        },
    }
}

/// How an app proves who it is: a token the owner creates, a sign-in the owner approves, or nothing
/// while both are off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConnectMode {
    Token,
    SignIn,
    Open,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConnectApp {
    Claude,
    ChatGpt,
    Poke,
    Grok,
    ClaudeCode,
    Codex,
    Cursor,
    OpenClaw,
    Hermes,
    Other,
}

/// What the page can explain for an app on this host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Guide {
    Ready { url: String, mode: ConnectMode },
    NoUrl,
    NeedsPublic,
    NeedsSignIn,
    NeedsHostUpdate,
}

/// One literal shell word. The owner pastes these commands into a terminal.
fn shell_word(value: &str) -> String {
    let safe = |b: u8| b.is_ascii_alphanumeric() || b"@%+=:,./_-".contains(&b);
    if !value.is_empty() && value.bytes().all(safe) {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
}

fn pretty(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

const OPENCLAW: Icon = Icon::svg(
    "openclaw",
    r#"<svg viewBox="0 0 120 120" fill="currentColor"><path fill-rule="evenodd" d="M60 10C30 10 15 35 15 55C15 75 30 95 45 100L45 110L55 110L55 100C55 100 60 102 65 100L65 110L75 110L75 100C90 95 105 75 105 55C105 35 90 10 60 10ZM45 29A6 6 0 1 0 45 41A6 6 0 1 0 45 29ZM75 29A6 6 0 1 0 75 41A6 6 0 1 0 75 29Z"/><path d="M20 45C5 40 0 50 5 60C10 70 20 65 25 55C28 48 25 45 20 45Z"/><path d="M100 45C115 40 120 50 115 60C110 70 100 65 95 55C92 48 95 45 100 45Z"/><path d="M45 15Q35 5 30 8M75 15Q85 5 90 8" fill="none" stroke="currentColor" stroke-width="6" stroke-linecap="round"/></svg>"#,
);

const POKE: Icon = Icon::svg(
    "poke",
    r#"<svg viewBox="-17.5 0 282 282" fill="currentColor"><path d="M243.615 78.7222C220.468 66.2037 195.76 57.5592 170.443 52.8178C167.377 52.2396 166.769 48.1342 169.518 46.6886C187.861 37.119 207.593 29.9779 228.28 25.6991C231.781 24.9763 234.125 21.6515 233.517 18.1243L231.26 5.40338C230.595 1.70275 227.094 -0.610148 223.391 0.141543C187.514 7.48499 154.183 22.5188 125.337 43.5951C124.18 44.4335 122.675 44.4335 121.518 43.5951C92.7297 22.5188 59.399 7.48499 23.5223 0.141543C19.8478 -0.610148 16.318 1.70275 15.6525 5.40338L13.3958 18.1243C12.7592 21.6515 15.1028 24.9763 18.6326 25.6991C39.3196 29.9779 59.0518 37.0901 77.3953 46.6886C80.1439 48.1342 79.5363 52.2396 76.4694 52.8178C51.1821 57.5881 26.4734 66.2037 3.35605 78.7511C0.144503 80.4858 -0.954946 84.5912 0.867825 87.7425L7.31986 98.9312C9.1137 102.025 13.0486 103.065 16.2023 101.389C35.9634 90.7493 56.9687 83.2613 78.4658 78.9246C81.5038 78.3175 83.6448 81.8735 81.6195 84.2443C64.0572 104.945 49.7065 128.565 39.4932 154.412C38.1334 157.823 39.9272 161.668 43.3702 162.912L55.4931 167.335C58.8493 168.549 62.5527 166.844 63.8547 163.519C73.4315 139.494 86.9721 117.608 103.608 98.5842C105.663 96.2424 109.54 97.8036 109.395 100.897C106.849 152.128 99.3553 202.838 87.0589 252.276C86.5091 254.473 84.5128 256.006 82.256 256.006H6.5676C2.95099 256.006 -0.000161202 258.955 -0.000161202 262.569V275.463C-0.000161202 279.077 2.95099 282.026 6.5676 282.026H240.432C244.049 282.026 247 279.077 247 275.463V262.569C247 258.955 244.049 256.006 240.432 256.006H117.178C115.066 256.006 113.504 254.04 113.995 251.987C126.031 201.797 133.294 150.393 135.637 98.4975C135.782 95.5486 139.398 94.2475 141.366 96.4737C158.87 115.989 173.076 138.597 183 163.519C184.331 166.844 188.006 168.578 191.362 167.335L203.514 162.912C206.957 161.668 208.751 157.823 207.391 154.412C197.177 128.565 182.827 104.945 165.264 84.2443C163.239 81.8735 165.38 78.2886 168.418 78.9246C189.944 83.2613 210.978 90.7493 230.768 101.389C233.922 103.094 237.857 102.054 239.651 98.9312L246.103 87.7425C247.926 84.5623 246.826 80.4858 243.615 78.7511V78.7222Z"/></svg>"#,
);

macro_rules! logo {
    ($name:literal) => {
        Icon::svg(
            $name,
            include_str!(concat!("../assets/provider-icons/", $name, ".svg")),
        )
    };
}

impl ConnectApp {
    pub(crate) const ALL: [Self; 10] = [
        Self::Claude,
        Self::ChatGpt,
        Self::Poke,
        Self::Grok,
        Self::ClaudeCode,
        Self::Codex,
        Self::Cursor,
        Self::OpenClaw,
        Self::Hermes,
        Self::Other,
    ];

    pub(crate) fn slug(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::ChatGpt => "chatgpt",
            Self::Poke => "poke",
            Self::Grok => "grok",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::OpenClaw => "openclaw",
            Self::Hermes => "hermes",
            Self::Other => "other",
        }
    }

    /// A product name is the same in every language. The Japanese for any other client.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::ChatGpt => "ChatGPT",
            Self::Poke => "Poke",
            Self::Grok => "Grok Bot",
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::Cursor => "Cursor",
            Self::OpenClaw => "OpenClaw",
            Self::Hermes => "Hermes Agent",
            Self::Other => "その他の MCP クライアント",
        }
    }

    pub(crate) fn icon(self) -> &'static Icon {
        static CODEX: Icon = logo!("codex");
        static CURSOR: Icon = logo!("cursor");
        static GROK: Icon = logo!("grok");
        static HERMES: Icon = logo!("hermes");
        static OPENCLAW_MARK: Icon = OPENCLAW;
        static POKE_MARK: Icon = POKE;
        match self {
            Self::Claude | Self::ClaudeCode => &icons::CLAUDE,
            Self::ChatGpt | Self::Codex => &CODEX,
            Self::Cursor => &CURSOR,
            Self::Grok => &GROK,
            Self::Hermes => &HERMES,
            Self::OpenClaw => &OPENCLAW_MARK,
            Self::Poke => &POKE_MARK,
            Self::Other => &icons::PLUG,
        }
    }

    pub(crate) fn docs(self) -> Option<&'static str> {
        Some(match self {
            Self::Claude => {
                "https://support.claude.com/en/articles/11175166-get-started-with-custom-connectors-using-remote-mcp"
            }
            Self::ChatGpt => "https://developers.openai.com/plugins/deploy/connect-chatgpt",
            Self::Poke => "https://poke.com/docs/mcp-servers",
            Self::Grok => "https://docs.grok.com/grok-bot/mcp",
            Self::ClaudeCode => "https://code.claude.com/docs/en/mcp",
            Self::Codex => "https://learn.chatgpt.com/docs/extend/mcp?surface=cli",
            Self::Cursor => "https://cursor.com/docs/context/mcp",
            Self::OpenClaw => "https://docs.openclaw.ai/tools/mcp",
            Self::Hermes => "https://hermesagent.com/docs/user-guide/features/mcp",
            Self::Other => return None,
        })
    }

    /// Runs in someone else's cloud: it needs an address outside this computer and signs in.
    fn in_the_cloud(self) -> bool {
        matches!(self, Self::Claude | Self::ChatGpt | Self::Poke | Self::Grok)
    }

    /// The page that opens the app, with Paseo filled in where the app takes that.
    pub(crate) fn open(self, url: &str) -> Option<String> {
        let filled = |base: &str, pairs: [(&str, &str); 2]| {
            let mut page = Url::parse(base).ok()?;
            page.query_pairs_mut().extend_pairs(pairs);
            Some(page.into())
        };
        match self {
            Self::Claude => filled(
                "https://claude.ai/customize/connectors?modal=add-custom-connector",
                [("connectorName", "Paseo"), ("connectorUrl", url)],
            ),
            Self::ChatGpt => Some("https://chatgpt.com/plugins".into()),
            Self::Poke => filled(
                "https://poke.com/integrations/new",
                [("name", "Paseo"), ("url", url)],
            ),
            Self::Grok => Some("https://x.ai/bot".into()),
            _ => None,
        }
    }

    /// Apps on this computer send a token while tokens are on, which every client can. Apps in the
    /// cloud sign in, over the owner's own URL or else the tunnel.
    pub(crate) fn guide(self, status: &McpServerStatus, signs_in: bool) -> Guide {
        let Some(first) = status.mcp_urls.first() else {
            return Guide::NoUrl;
        };
        let oauth = status.auth.oauth == Some(true);
        if self.in_the_cloud() {
            if !signs_in {
                return Guide::NeedsHostUpdate;
            }
            if !oauth {
                return Guide::NeedsSignIn;
            }
            return match internet_url(status) {
                Some(url) => Guide::Ready {
                    url: url.clone(),
                    mode: ConnectMode::SignIn,
                },
                None => Guide::NeedsPublic,
            };
        }
        let url = if status.public_url.as_option().is_some() {
            first
        } else {
            local_url(status).unwrap_or(first)
        };
        Guide::Ready {
            url: url.clone(),
            mode: if status.auth.bearer_tokens {
                ConnectMode::Token
            } else if oauth {
                ConnectMode::SignIn
            } else {
                ConnectMode::Open
            },
        }
    }

    /// What the owner copies into the app: a command, a config entry, or a chat message. Until
    /// there is a token, its place shows `<token>`.
    pub(crate) fn snippet(
        self,
        url: &str,
        mode: ConnectMode,
        token: Option<&str>,
    ) -> Option<String> {
        let token = (mode == ConnectMode::Token).then(|| token.unwrap_or("<token>"));
        let bearer = token.map(|token| format!("Bearer {token}"));
        let signs_in = mode == ConnectMode::SignIn;
        let word = shell_word(url);
        Some(match self {
            Self::Grok => format!("Add the MCP server {url} and connect it."),
            Self::ClaudeCode => {
                let add = format!("claude mcp add --transport http paseo {word}");
                match &bearer {
                    Some(bearer) => {
                        let header = shell_word(&format!("Authorization: {bearer}"));
                        format!("{add} --header {header}")
                    }
                    None => add,
                }
            }
            Self::Codex => {
                let add = format!("codex mcp add paseo --url {word}");
                match token {
                    // Codex reads the token from the environment, so config.toml never has it.
                    Some(token) => format!(
                        "export PASEO_MCP_TOKEN={}\n{add} --bearer-token-env-var PASEO_MCP_TOKEN",
                        shell_word(token)
                    ),
                    None if signs_in => format!("{add}\ncodex mcp login paseo"),
                    None => add,
                }
            }
            Self::Cursor => {
                let mut server = json!({"url": url});
                if let Some(bearer) = &bearer {
                    server["headers"] = json!({"Authorization": bearer});
                }
                pretty(&json!({"mcpServers": {"paseo": server}}))
            }
            // OpenClaw's MCP commands refuse to change its config while the Gateway runs.
            Self::OpenClaw if signs_in => format!(
                "openclaw gateway stop\nopenclaw mcp add paseo --url {word} --transport \
                 streamable-http --auth oauth\nopenclaw mcp login paseo\nopenclaw gateway start"
            ),
            Self::OpenClaw => {
                let mut entry = json!({"url": url, "transport": "streamable-http"});
                if let Some(bearer) = &bearer {
                    entry["headers"] = json!({"Authorization": bearer});
                }
                format!("openclaw mcp set paseo {}", shell_word(&entry.to_string()))
            }
            Self::Hermes => {
                // A JSON string is a YAML string.
                let mut config = format!("mcp_servers:\n  paseo:\n    url: {}", json!(url));
                match &bearer {
                    Some(bearer) => config.push_str(&format!(
                        "\n    headers:\n      Authorization: {}",
                        json!(bearer)
                    )),
                    None if signs_in => config.push_str("\n    auth: oauth"),
                    None => {}
                }
                config
            }
            Self::Claude | Self::ChatGpt | Self::Poke | Self::Other => return None,
        })
    }

    /// The steps as one Japanese text, a step per line.
    pub(crate) fn steps(self, mode: ConnectMode) -> &'static str {
        use ConnectMode::{Open, SignIn, Token};
        match (self, mode) {
            (Self::Hermes, Token) => {
                "下でトークンを作成します。\n下のセットアップを ~/.hermes/config.yaml に追加します。\nHermes で /reload mcp を実行するか、新しいセッションを開始します。"
            }
            (Self::OpenClaw, Token) => {
                "下でトークンを作成します。\n下のコマンドを実行して、トークン付きで Paseo を保存します。"
            }
            (Self::ClaudeCode, Token) => {
                "下でトークンを作成します。\n下のコマンドをターミナルで実行します。"
            }
            (Self::Codex, Token) => {
                "下でトークンを作成します。\n下のコマンドをターミナルで実行します。\nCodex は起動時に PASEO_MCP_TOKEN からトークンを読み込むため、この変数をシェルのプロファイルにも設定してください。"
            }
            (Self::Cursor, Token) => {
                "下でトークンを作成します。\n下のセットアップを ~/.cursor/mcp.json に追加します。"
            }
            (_, Token) => {
                "下でトークンを作成します。\nMCP URL でリモート MCP サーバーを追加し、Authorization ヘッダーで Bearer <token> としてトークンを送信します。"
            }
            (Self::Claude, _) => {
                "「Claude を開く」を選び、Add を選びます。\nConnect を選び、Paseo でサインインを承認します。"
            }
            (Self::ChatGpt, _) => {
                "MCP URL をコピーし、「ChatGPT を開く」を選びます。\n+ を選び、Add custom MCP server を選びます。URL を貼り付けて OAuth を選びます。\nプラグインとして作成してインストールし、Paseo でサインインを承認します。"
            }
            (Self::Poke, _) => {
                "「Poke を開く」を選び、連携を追加します。\nPaseo でサインインを承認します。"
            }
            (Self::Grok, _) => {
                "メッセージをコピーし、「Grok Bot を開く」を選びます。\nいずれかの Grok Bot にメッセージを送り、Paseo でサインインを承認します。\nすべての Grok Bot がこの接続を共有します。"
            }
            (Self::Hermes, SignIn) => {
                "下のセットアップを ~/.hermes/config.yaml に追加します。\nターミナルで hermes mcp login paseo を実行し、Paseo でサインインを承認します。\nHermes で /reload mcp を実行するか、新しいセッションを開始します。"
            }
            (Self::ClaudeCode, SignIn) => {
                "下のコマンドをターミナルで実行します。\nClaude Code で /mcp を実行し、paseo を選んでサインインします。\nPaseo でサインインを承認します。"
            }
            (Self::Cursor, SignIn) => {
                "下のセットアップを ~/.cursor/mcp.json に追加します。\nCursor の MCP 設定で paseo にサインインします。\nPaseo でサインインを承認します。"
            }
            (Self::OpenClaw, SignIn) => {
                "OpenClaw が動いている環境でコマンドを実行します。\nログインが開いたら、Paseo でサインインを承認します。"
            }
            (Self::Codex, SignIn) => {
                "下のコマンドをターミナルで実行します。\nlogin コマンドでブラウザーが開きます。そこでサインインし、Paseo でサインインを承認します。"
            }
            (Self::Other, SignIn) => {
                "MCP URL でリモート MCP サーバーを追加します。\nアプリに求められたらサインインし、Paseo でサインインを承認します。"
            }
            (Self::Hermes, Open) => {
                "下のセットアップを ~/.hermes/config.yaml に追加します。\nHermes で /reload mcp を実行するか、新しいセッションを開始します。"
            }
            (Self::OpenClaw, Open) => "下のコマンドを実行して Paseo を保存します。",
            (Self::ClaudeCode | Self::Codex, Open) => "下のコマンドをターミナルで実行します。",
            (Self::Cursor, Open) => "下のセットアップを ~/.cursor/mcp.json に追加します。",
            (Self::Other, Open) => "MCP URL でリモート MCP サーバーを追加します。",
        }
    }
}

/// An HTTPS address that is not this computer's: the owner's own, which does not change, or else
/// the tunnel's.
fn internet_url(status: &McpServerStatus) -> Option<&String> {
    let outside = |url: &str| {
        let Ok(url) = Url::parse(url) else {
            return false;
        };
        url.scheme() == "https"
            && match url.host() {
                Some(url::Host::Domain(name)) => {
                    name != "localhost" && !name.ends_with(".localhost")
                }
                Some(url::Host::Ipv4(ip)) => !ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => !ip.is_loopback(),
                None => false,
            }
    };
    [UrlKind::Public, UrlKind::Tunnel]
        .into_iter()
        .find_map(|kind| {
            let fits = |url: &&String| outside(url) && url_kind(status, url) == kind;
            status.mcp_urls.iter().find(fits)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(patch: serde_json::Value) -> McpServerStatus {
        let mut status = json!({
            "enabled": true, "tunnel": null, "publicUrl": null,
            "mcpUrls": ["http://192.168.1.20:6767/mcp", "http://127.0.0.1:6767/mcp"],
            "auth": {"bearerTokens": true, "oauth": false, "defaultPermissions": []}
        });
        for (key, value) in patch.as_object().unwrap() {
            status[key] = value.clone();
        }
        serde_json::from_value(status).unwrap()
    }

    fn tunnel(state: &str, url: Option<&str>, error: Option<&str>) -> serde_json::Value {
        json!({"providerId": "cloud", "state": state, "url": url, "stability": "ephemeral",
            "detail": null, "error": error})
    }

    const TUNNEL: &str = "https://demo.trycloudflare.example";

    #[test]
    fn every_address_has_its_kind() {
        let status = status(json!({
            "publicUrl": "https://mcp.example.com", "tunnel": tunnel("ready", Some(TUNNEL), None),
            "mcpUrls": ["https://mcp.example.com/mcp", format!("{TUNNEL}/mcp"),
                "http://192.168.1.20:6767/mcp", "http://127.0.0.1:6767/mcp"]
        }));
        let kinds: Vec<_> = status
            .mcp_urls
            .iter()
            .map(|url| url_kind(&status, url))
            .collect();
        use UrlKind::*;
        assert_eq!(kinds, [Public, Tunnel, Network, Local]);
        assert_eq!(custom_url(&status), status.mcp_urls.first());
    }

    #[test]
    fn a_tunnel_waits_connects_and_fails() {
        let view = |patch| {
            let status = status(patch);
            format!("{:?}", tunnel_view(&status))
        };
        assert_eq!(view(json!({})), "None { requires_auth: false }");
        assert!(
            view(json!({"enabled": false, "tunnel": tunnel("closed", None, None)}))
                .starts_with("Waiting")
        );
        // The server opens a closed tunnel again.
        assert!(view(json!({"tunnel": tunnel("closed", None, None)})).starts_with("Connecting"));
        assert!(view(json!({"tunnel": tunnel("closed", None, Some("gone"))})).contains("gone"));
        let ready = view(json!({
            "tunnel": tunnel("ready", Some(TUNNEL), None), "mcpUrls": [format!("{TUNNEL}/mcp")]
        }));
        assert!(
            ready.starts_with("Ready") && ready.contains("ephemeral: true"),
            "{ready}"
        );
    }

    #[test]
    fn apps_in_the_cloud_need_a_sign_in_and_a_public_address() {
        let claude = |patch, signs_in| ConnectApp::Claude.guide(&status(patch), signs_in);
        let oauth = json!({"bearerTokens": true, "oauth": true, "defaultPermissions": []});
        assert_eq!(claude(json!({"mcpUrls": []}), true), Guide::NoUrl);
        assert_eq!(claude(json!({}), false), Guide::NeedsHostUpdate);
        assert_eq!(claude(json!({}), true), Guide::NeedsSignIn);
        assert_eq!(claude(json!({"auth": oauth}), true), Guide::NeedsPublic);
        let url = format!("{TUNNEL}/mcp");
        let guide = claude(
            json!({"auth": oauth, "tunnel": tunnel("ready", Some(TUNNEL), None), "mcpUrls": [url]}),
            true,
        );
        let mode = ConnectMode::SignIn;
        assert_eq!(guide, Guide::Ready { url, mode });
        // An app on this computer uses the local address and a token.
        assert_eq!(
            ConnectApp::Codex.guide(&status(json!({})), true),
            Guide::Ready {
                url: "http://127.0.0.1:6767/mcp".into(),
                mode: ConnectMode::Token
            }
        );
    }

    #[test]
    fn snippets_quote_what_a_shell_would_read() {
        let url = "http://127.0.0.1:6767/mcp";
        let snippet = |app: ConnectApp, mode, token| app.snippet(url, mode, token).unwrap();
        assert_eq!(
            snippet(ConnectApp::ClaudeCode, ConnectMode::Token, Some("pmcp_a_b")),
            "claude mcp add --transport http paseo http://127.0.0.1:6767/mcp --header \
             'Authorization: Bearer pmcp_a_b'"
        );
        assert_eq!(
            snippet(ConnectApp::Codex, ConnectMode::Token, None),
            "export PASEO_MCP_TOKEN='<token>'\ncodex mcp add paseo --url \
             http://127.0.0.1:6767/mcp --bearer-token-env-var PASEO_MCP_TOKEN"
        );
        assert_eq!(
            snippet(ConnectApp::Hermes, ConnectMode::SignIn, None),
            "mcp_servers:\n  paseo:\n    url: \"http://127.0.0.1:6767/mcp\"\n    auth: oauth"
        );
        assert_eq!(
            shell_word("https://a.example/$(id)'"),
            r"'https://a.example/$(id)'\'''"
        );
        assert_eq!(
            ConnectApp::Claude.open("https://a.example/mcp").unwrap(),
            "https://claude.ai/customize/connectors?modal=add-custom-connector&connectorName=\
             Paseo&connectorUrl=https%3A%2F%2Fa.example%2Fmcp"
        );
    }
}
