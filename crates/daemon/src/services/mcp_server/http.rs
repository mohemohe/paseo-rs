//! The routes: MCP itself, OAuth discovery, registration, the sign-in pages and token exchange.
//! The daemon's port and the tunnel's listener answer the same way.
use std::io;
use std::sync::Weak;
use std::time::Duration;

use paseo_protocol::{DaemonPermission, McpServerAuthKind};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncReadExt, AsyncWrite, BufReader};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::http::StatusCode;

use super::approvals::{OpenError, Outcome};
use super::oauth::{self, OAuthError, OAuthServer, Refusal};
use super::pages::{self, CodePage};
use super::store::{Issue, IssueError};
use super::{Auth, Inner, McpServer, origins, public_url, tunnel_origin};
use crate::router::unix_time_ms;
use crate::services::file_download::read_head;
use crate::services::mcp_http::{BODY_LIMIT, Request, write_response};
use crate::services::paseo_tools::ToolScope;
use crate::services::paseo_tools::mcp::McpServerInfo;

const FORM_LIMIT: usize = 16 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const PROTECTED_RESOURCE: &str = "/.well-known/oauth-protected-resource";
const AUTHORIZE: &str = "/oauth/authorize";
const PENDING: &str = "/oauth/authorize/pending/";
const CODE: &str = "/oauth/authorize/code";

const SERVER_INFO: McpServerInfo = McpServerInfo {
    name: "paseo",
    version: env!("CARGO_PKG_VERSION"),
};

/// The CSP leaves out `form-action` on purpose: browsers apply it to the redirect that follows a
/// form post, which would block the way back to the app.
const PAGE_HEADERS: &str = "Content-Security-Policy: default-src 'none'; style-src \
    'unsafe-inline'; frame-ancestors 'none'\r\nX-Frame-Options: DENY\r\nCache-Control: no-store\
    \r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n";

struct Reply {
    response: (StatusCode, &'static str, String),
    headers: String,
}

fn json_reply(status: StatusCode, body: Value) -> Reply {
    Reply {
        response: (status, "application/json", body.to_string()),
        headers: "Cache-Control: no-store\r\n".into(),
    }
}

fn error_reply(status: StatusCode, error: &str, description: &str) -> Reply {
    json_reply(
        status,
        json!({"error": error, "error_description": description}),
    )
}

fn not_found() -> Reply {
    json_reply(StatusCode::NOT_FOUND, json!({"error": "not_found"}))
}

fn page(status: StatusCode, html: String) -> Reply {
    Reply {
        response: (status, "text/html; charset=utf-8", html),
        headers: PAGE_HEADERS.into(),
    }
}

/// `location` is a serialized URL or path, which has no control characters.
fn redirect(location: &str) -> Reply {
    Reply {
        response: (StatusCode::SEE_OTHER, "", String::new()),
        headers: format!("{PAGE_HEADERS}Location: {location}\r\n"),
    }
}

/// The text of `Authorization: Bearer <text>`.
fn bearer<'a>(request: &'a Request<'_>) -> Option<&'a str> {
    let value = request.header("Authorization")?;
    let (scheme, token) = value.split_once(char::is_whitespace)?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer")
        && !token.is_empty()
        && !token.contains(char::is_whitespace))
    .then_some(token)
}

fn denied(auth: &Auth, token: bool, origin: Option<&str>) -> Reply {
    let mut challenge = Vec::new();
    if token {
        challenge.push(r#"error="invalid_token""#.to_owned());
    }
    // MCP clients find the authorization server through this on their own.
    if let (true, Some(origin)) = (auth.oauth, origin) {
        challenge.push(format!(
            r#"resource_metadata="{origin}{PROTECTED_RESOURCE}""#
        ));
    }
    let space = if challenge.is_empty() { "" } else { " " };
    let description = match (auth.bearer_tokens, auth.oauth) {
        (_, false) => "Provide a valid MCP Server token from Paseo Settings.",
        (false, true) => "Sign in to Paseo first.",
        (true, true) => {
            "Sign in to Paseo, or provide a valid MCP Server token from Paseo Settings."
        }
    };
    let error = if token {
        "invalid_token"
    } else {
        "unauthorized"
    };
    let mut reply = error_reply(StatusCode::UNAUTHORIZED, error, description);
    reply.headers.push_str(&format!(
        "WWW-Authenticate: Bearer{space}{}\r\n",
        challenge.join(", ")
    ));
    reply
}

/// Reads what is left of a small body, since closing with it unread would reset the reply.
async fn drain(request: &Request<'_>, reader: impl AsyncBufRead + Unpin) {
    let size = request.content_length().unwrap_or_default().min(64 * 1024);
    let mut rest = reader.take(size as u64);
    let mut sink = tokio::io::sink();
    let read = tokio::io::copy(&mut rest, &mut sink);
    let _ = tokio::time::timeout(REQUEST_TIMEOUT, read).await;
}

async fn small_body(
    request: &Request<'_>,
    reader: impl AsyncBufRead + Unpin,
) -> Result<Vec<u8>, Reply> {
    let invalid = |status| json_reply(status, json!({"error": "invalid_request"}));
    match tokio::time::timeout(REQUEST_TIMEOUT, request.body(reader, FORM_LIMIT)).await {
        Ok(Ok(body)) => Ok(body),
        Ok(Err(error)) if error.kind() == io::ErrorKind::FileTooLarge => {
            Err(invalid(StatusCode::PAYLOAD_TOO_LARGE))
        }
        Ok(Err(_)) => Err(invalid(StatusCode::BAD_REQUEST)),
        Err(_) => Err(invalid(StatusCode::REQUEST_TIMEOUT)),
    }
}

async fn form(
    request: &Request<'_>,
    reader: impl AsyncBufRead + Unpin,
) -> Result<oauth::Params, Reply> {
    let body = small_body(request, reader).await?;
    let is_form = request.media_type() == Some("application/x-www-form-urlencoded".into());
    Ok(if is_form {
        oauth::params(&body)
    } else {
        Vec::new()
    })
}

impl McpServer {
    /// Serves one request that reached the daemon's port, or the tunnel's listener.
    pub(in crate::services) async fn serve(
        &self,
        mut reader: impl AsyncBufRead + Unpin,
        writer: impl AsyncWrite + Unpin,
        head: &[u8],
        tunnel: bool,
    ) -> io::Result<()> {
        let Some(request) = Request::parse(head) else {
            return Ok(());
        };
        let Reply { response, headers } = Box::pin(self.reply(&request, &mut reader, tunnel)).await;
        write_response(writer, response, &headers).await
    }

    async fn reply(
        &self,
        request: &Request<'_>,
        reader: &mut (impl AsyncBufRead + Unpin),
        tunnel: bool,
    ) -> Reply {
        match request.path.strip_suffix('/').unwrap_or(request.path) {
            "/mcp" => self.mcp(request, reader, tunnel).await,
            // The address before MCP Server existed.
            "/mcp/agents" if !tunnel => self.mcp(request, reader, tunnel).await,
            path if path.starts_with("/oauth/") || path.starts_with("/.well-known/oauth-") => {
                self.oauth(request, path, reader, tunnel).await
            }
            _ => {
                drain(request, reader).await;
                not_found()
            }
        }
    }

    /// The owner's address a request reached. A tunnel may rewrite `Host`, so what arrives over it
    /// answers as the tunnel whatever its headers say.
    async fn origin(&self, request: &Request<'_>, tunnel: bool) -> Option<String> {
        if tunnel {
            let live = self.0.live.lock().unwrap();
            return live.tunnel.as_ref().and_then(tunnel_origin);
        }
        let config = self.0.tools.config().mcp_server().await;
        let origins = origins::known(self.0.listen, public_url(&config), || {
            self.interface_addresses()
        });
        origins::reached(
            origins,
            request.header("X-Forwarded-Host"),
            request.header("Host"),
        )
    }

    /// `None` while MCP Server is off.
    fn auth(&self) -> Option<Auth> {
        let live = self.0.live.lock().unwrap();
        live.active.then(|| live.auth.clone())
    }

    /// The permissions a request carries. While any method is on, only a credential of an enabled
    /// kind grants anything: a missing or refused one never falls back to the defaults.
    fn permissions(&self, auth: &Auth, token: Option<&str>) -> Option<Vec<DaemonPermission>> {
        if auth.is_open() {
            return Some(auth.default_permissions.clone());
        }
        let used = self.0.store.lock().unwrap().authenticate(
            token?,
            |kind| auth.accepts(kind),
            unix_time_ms(),
        );
        let used = used.unwrap_or_else(|error| {
            tracing::error!(%error, "MCP Server could not read its tokens");
            None
        })?;
        if used.recorded {
            self.0.access_changes.send_replace(());
        }
        Some(used.permissions)
    }

    async fn mcp(
        &self,
        request: &Request<'_>,
        reader: &mut (impl AsyncBufRead + Unpin),
        tunnel: bool,
    ) -> Reply {
        let Some(auth) = self.auth() else {
            drain(request, reader).await;
            return not_found();
        };
        // MCP clients call from servers or CLIs. A page in a browser must never reach this, even
        // without auth.
        if request.header("Origin").is_some() {
            drain(request, reader).await;
            return error_reply(
                StatusCode::FORBIDDEN,
                "forbidden",
                "Browser requests are refused.",
            );
        }
        let token = bearer(request);
        let Some(permissions) = self.permissions(&auth, token) else {
            drain(request, reader).await;
            let origin = self.origin(request, tunnel).await;
            return denied(&auth, token.is_some(), origin.as_deref());
        };
        if request.method != "POST" {
            drain(request, reader).await;
            let mut reply = json_reply(
                StatusCode::METHOD_NOT_ALLOWED,
                json!({
                    "jsonrpc": "2.0",
                    "error": {"code": -32000, "message": "Method not allowed"},
                    "id": null,
                }),
            );
            reply.headers.push_str("Allow: POST\r\n");
            return reply;
        }
        let response = match request.message(reader, BODY_LIMIT).await {
            Ok(message) => {
                let scope = ToolScope::Granted(permissions.into());
                request
                    .answer(message, &self.0.tools, &scope, &SERVER_INFO)
                    .await
            }
            Err(response) => response,
        };
        Reply {
            response,
            headers: String::new(),
        }
    }

    /// Sign-in exists only while it is on, and answers only for one of the owner's addresses.
    async fn oauth(
        &self,
        request: &Request<'_>,
        path: &str,
        reader: &mut (impl AsyncBufRead + Unpin),
        tunnel: bool,
    ) -> Reply {
        if !self.auth().is_some_and(|auth| auth.oauth) {
            drain(request, reader).await;
            return not_found();
        }
        let Some(issuer) = self.origin(request, tunnel).await else {
            drain(request, reader).await;
            return error_reply(
                StatusCode::MISDIRECTED_REQUEST,
                "misdirected_request",
                "This address is not one Paseo knows. Add it as a custom URL in Paseo's MCP \
                 Server settings.",
            );
        };
        let server = match self.oauth_server() {
            Ok(server) => server,
            Err(reason) => {
                drain(request, reader).await;
                return error_reply(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "temporarily_unavailable",
                    &reason,
                );
            }
        };
        match (request.method, path) {
            ("GET", path)
                if path
                    .strip_prefix(PROTECTED_RESOURCE)
                    .is_some_and(|rest| matches!(rest, "" | "/mcp")) =>
            {
                json_reply(StatusCode::OK, oauth::protected_resource_metadata(&issuer))
            }
            ("GET", "/.well-known/oauth-authorization-server") => json_reply(
                StatusCode::OK,
                oauth::authorization_server_metadata(&issuer),
            ),
            ("POST", "/oauth/register") => match small_body(request, reader).await {
                Ok(body) => register(&server, request, &body),
                Err(reply) => reply,
            },
            ("GET", AUTHORIZE) => self.authorize(&server, request, &issuer),
            ("GET", CODE) => match authorization(&server, request, &issuer) {
                Ok(request) => code_page(StatusCode::OK, &request, None, None),
                Err(reply) => reply,
            },
            ("POST", CODE) => {
                let form = match form(request, reader).await {
                    Ok(form) => form,
                    Err(reply) => return reply,
                };
                match authorization(&server, request, &issuer) {
                    Ok(request) => self.redeem(&server, &request, &form),
                    Err(reply) => reply,
                }
            }
            ("GET", path) if path.starts_with(PENDING) => {
                self.pending(&server, &path[PENDING.len()..])
            }
            ("POST", "/oauth/token") => match form(request, reader).await {
                Ok(form) => {
                    let mut reply = self.token(&server, &form, &issuer);
                    reply.headers.push_str("Pragma: no-cache\r\n");
                    reply
                }
                Err(reply) => reply,
            },
            _ => {
                drain(request, reader).await;
                not_found()
            }
        }
    }

    fn authorize(&self, server: &OAuthServer, request: &Request<'_>, issuer: &str) -> Reply {
        let request = match authorization(server, request, issuer) {
            Ok(request) => request,
            Err(reply) => return reply,
        };
        let opened = self
            .0
            .approvals
            .lock()
            .unwrap()
            .open(&request, unix_time_ms());
        match opened {
            Ok((browser_key, new)) => {
                if new {
                    self.0.access_changes.send_replace(());
                    self.expire_approvals_later();
                }
                redirect(&format!("{PENDING}{browser_key}"))
            }
            // Anyone who reaches the server can fill the waiting places. A code still works.
            Err(OpenError::Limit) => code_page(
                StatusCode::OK,
                &request,
                Some("Too many sign-ins are waiting in Paseo. Use an approval code instead."),
                None,
            ),
            Err(OpenError::Io(error)) => failed(&error),
        }
    }

    fn pending(&self, server: &OAuthServer, browser_key: &str) -> Reply {
        let now = unix_time_ms();
        let entry = self.0.approvals.lock().unwrap().take(browser_key, now);
        let Some(entry) = entry else {
            return page(
                StatusCode::GONE,
                pages::error(
                    "Sign-in expired",
                    "This sign-in is no longer waiting. Start again from the app.",
                ),
            );
        };
        match entry.outcome {
            Outcome::Pending => page(
                StatusCode::OK,
                pages::waiting(
                    &entry.approval.client_name,
                    &entry.approval.redirect_host,
                    &entry.approval.verification_code,
                    &format!("{CODE}?{}", entry.request.query()),
                ),
            ),
            Outcome::Approved(permissions) => approved(server, &entry.request, permissions),
            Outcome::Denied => redirect(&entry.request.denied("The owner denied this sign-in.")),
        }
    }

    fn redeem(
        &self,
        server: &OAuthServer,
        request: &oauth::Request,
        form: &oauth::Params,
    ) -> Reply {
        let code = form
            .iter()
            .find(|(name, _)| name == "code")
            .map_or("", |(_, value)| value);
        let permissions = self
            .0
            .approvals
            .lock()
            .unwrap()
            .redeem(request, code, unix_time_ms());
        let Some(permissions) = permissions else {
            return code_page(
                StatusCode::BAD_REQUEST,
                request,
                None,
                Some("That code is wrong or expired."),
            );
        };
        self.0.access_changes.send_replace(());
        approved(server, request, permissions)
    }

    fn token(&self, server: &OAuthServer, form: &oauth::Params, issuer: &str) -> Reply {
        let now = unix_time_ms();
        let grant = match server.exchange(form, issuer, now) {
            Ok(grant) => grant,
            Err(OAuthError(error, description)) => {
                let status = if error == "invalid_client" {
                    StatusCode::UNAUTHORIZED
                } else {
                    StatusCode::BAD_REQUEST
                };
                return error_reply(status, error, &description);
            }
        };
        let issued = self.0.store.lock().unwrap().issue(
            Issue {
                label: &grant.client_name,
                kind: McpServerAuthKind::Oauth,
                permissions: &grant.permissions,
                expires_at: None,
                redirect_host: Some(grant.redirect_host),
            },
            now,
        );
        match issued {
            Ok((_, token)) => {
                self.0.access_changes.send_replace(());
                json_reply(
                    StatusCode::OK,
                    json!({"access_token": token, "token_type": "Bearer"}),
                )
            }
            Err(error @ IssueError::Limit) => {
                error_reply(StatusCode::BAD_REQUEST, "invalid_grant", &error.to_string())
            }
            Err(IssueError::Database(error)) => failed(&error),
        }
    }
}

fn failed(error: &dyn std::fmt::Display) -> Reply {
    tracing::error!(%error, "MCP Server request failed");
    json_reply(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"error": "server_error"}),
    )
}

fn approved(
    server: &OAuthServer,
    request: &oauth::Request,
    permissions: Vec<DaemonPermission>,
) -> Reply {
    match server.approve(request, permissions, unix_time_ms()) {
        Ok(location) => redirect(&location),
        Err(error) => failed(&error),
    }
}

fn register(server: &OAuthServer, request: &Request<'_>, body: &[u8]) -> Reply {
    let is_json = request.media_type() == Some("application/json".into());
    let body: Value = if is_json {
        match serde_json::from_slice(body) {
            Ok(body) => body,
            Err(_) => {
                return json_reply(StatusCode::BAD_REQUEST, json!({"error": "invalid_request"}));
            }
        }
    } else {
        Value::Null
    };
    match server.register(&body) {
        Ok(client) => json_reply(
            StatusCode::CREATED,
            json!({
                "client_id": client.id,
                "client_name": client.name,
                "redirect_uris": client.redirect_uris,
                "token_endpoint_auth_method": "none",
                "grant_types": ["authorization_code"],
                "response_types": ["code"],
            }),
        ),
        Err(OAuthError(error, description)) => {
            error_reply(StatusCode::BAD_REQUEST, error, &description)
        }
    }
}

/// The checked authorize query. `Err` already answers the browser.
fn authorization(
    server: &OAuthServer,
    request: &Request<'_>,
    issuer: &str,
) -> Result<oauth::Request, Reply> {
    let query = oauth::params(request.query.as_bytes());
    server
        .check(&query, issuer)
        .map_err(|refusal| match refusal {
            Refusal::Page(message) => page(
                StatusCode::BAD_REQUEST,
                pages::error("Sign-in failed", message),
            ),
            Refusal::Redirect(to) => redirect(&to),
        })
}

fn code_page(
    status: StatusCode,
    request: &oauth::Request,
    notice: Option<&str>,
    error: Option<&str>,
) -> Reply {
    let query = request.query();
    page(
        status,
        pages::code(CodePage {
            client: &request.client.name,
            redirect_host: &request.redirect_host(),
            form_path: &format!("{CODE}?{query}"),
            waiting_path: &format!("{AUTHORIZE}?{query}"),
            notice,
            error,
        }),
    )
}

/// What a tunnel reaches: only the MCP Server's routes. Ends its connections when aborted.
pub(super) async fn serve_tunnel(listener: TcpListener, server: Weak<Inner>) {
    let mut connections = tokio::task::JoinSet::new();
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        };
        while connections.try_join_next().is_some() {}
        let Some(server) = server.upgrade() else {
            return;
        };
        connections.spawn(async move {
            let (reader, writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            let head = tokio::time::timeout(REQUEST_TIMEOUT, read_head(&mut reader)).await;
            if let Ok(Ok(head)) = head {
                let _ = McpServer(server).serve(reader, writer, &head, true).await;
            }
        });
    }
}
