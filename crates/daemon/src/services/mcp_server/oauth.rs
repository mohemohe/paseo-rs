//! The OAuth 2.1 authorization server: dynamic client registration, checks of authorization
//! requests, and PKCE code exchange. It keeps only short-lived codes, in memory.
use std::collections::HashMap;
use std::sync::Mutex;

use paseo_core::auth::{random_bytes, tokens_equal};
use paseo_protocol::DaemonPermission;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::{Url, form_urlencoded};

use super::origins::{authority, is_https_or_loopback};
use super::{base64url_decode, base64url_encode};

const AUTHORIZATION_CODE_TTL_MS: i64 = 60_000;
const MAX_OUTSTANDING_CODES: usize = 100;
const MAX_CLIENT_NAME_LENGTH: usize = 100;
const MAX_REDIRECT_URIS: usize = 10;
const MAX_REDIRECT_URI_LENGTH: usize = 512;
const MAX_CLIENT_ID_LENGTH: usize = 8_192;

/// Decoded names and values of a query or a form, in order.
pub(super) type Params = Vec<(String, String)>;

pub(super) fn params(encoded: &[u8]) -> Params {
    form_urlencoded::parse(encoded).into_owned().collect()
}

fn single<'a>(params: &'a Params, name: &str) -> Option<&'a str> {
    let mut values = params.iter().filter(|(key, _)| key == name);
    let (_, value) = values.next()?;
    values.next().is_none().then_some(value)
}

/// The MCP endpoint `issuer` issues tokens for. An issuer has no trailing slash.
fn resource(issuer: &str) -> String {
    format!("{issuer}/mcp")
}

pub(super) fn protected_resource_metadata(issuer: &str) -> Value {
    json!({
        "resource": resource(issuer),
        "authorization_servers": [issuer],
        "bearer_methods_supported": ["header"],
        "resource_name": "Paseo",
    })
}

pub(super) fn authorization_server_metadata(issuer: &str) -> Value {
    json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/oauth/authorize"),
        "token_endpoint": format!("{issuer}/oauth/token"),
        "registration_endpoint": format!("{issuer}/oauth/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "authorization_response_iss_parameter_supported": true,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Client {
    pub id: String,
    pub name: String,
    pub redirect_uris: Vec<String>,
}

/// An app asks for access, and everything about the request checked out.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Request {
    pub client: Client,
    pub redirect_uri: String,
    pub code_challenge: String,
    state: Option<String>,
    issuer: String,
}

impl Request {
    pub(super) fn redirect_host(&self) -> String {
        host_of(&self.redirect_uri)
    }

    /// The authorize query that names this request again, for pages that continue it.
    pub(super) fn query(&self) -> String {
        let mut query = form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client.id)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("code_challenge", &self.code_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", &resource(&self.issuer));
        if let Some(state) = &self.state {
            query.append_pair("state", state);
        }
        query.finish()
    }

    /// Where the browser goes when the owner refuses.
    pub(super) fn denied(&self, description: &str) -> String {
        with_query(
            &self.redirect_uri,
            &[
                ("error", Some("access_denied")),
                ("error_description", Some(description)),
                ("state", self.state.as_deref()),
                ("iss", Some(&self.issuer)),
            ],
        )
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Refusal {
    /// The client or its redirect cannot be trusted: show an error page, never redirect.
    Page(&'static str),
    /// A verified redirect exists, so the error goes back to the app.
    Redirect(String),
}

/// An OAuth error code and its description.
#[derive(Debug, PartialEq)]
pub(super) struct OAuthError(pub &'static str, pub String);

#[derive(Debug, PartialEq)]
pub(super) struct Grant {
    pub client_name: String,
    pub redirect_host: String,
    pub permissions: Vec<DaemonPermission>,
}

struct PendingCode {
    client_id: String,
    client_name: String,
    redirect_uri: String,
    code_challenge: String,
    issuer: String,
    permissions: Vec<DaemonPermission>,
    expires_at: i64,
}

/// What a client ID carries, so nothing is stored for a registered app.
#[derive(Serialize, Deserialize)]
struct ClientPayload {
    v: u8,
    n: String,
    r: Vec<String>,
}

pub(super) struct OAuthServer {
    key: [u8; 32],
    codes: Mutex<HashMap<String, PendingCode>>,
}

fn host_of(uri: &str) -> String {
    Url::parse(uri)
        .map(|url| authority(&url))
        .unwrap_or_default()
}

fn parse_redirect(value: &str) -> Option<Url> {
    // `Url::fragment` alone would miss that RFC 6749 §3.1.2 forbids empty fragments as well.
    if value.encode_utf16().count() > MAX_REDIRECT_URI_LENGTH || value.contains('#') {
        return None;
    }
    let url = Url::parse(value).ok()?;
    (is_https_or_loopback(&url) && url.username().is_empty() && url.password().is_none())
        .then_some(url)
}

/// Loopback redirects ignore the port (RFC 8252 §7.3). HTTPS redirects match exactly.
fn redirect_matches(registered: &str, presented: &str) -> bool {
    let (Some(left), Some(right)) = (parse_redirect(registered), parse_redirect(presented)) else {
        return false;
    };
    if left.scheme() == "https" || right.scheme() == "https" {
        return left == right;
    }
    left.host_str() == right.host_str()
        && left.path() == right.path()
        && left.query().unwrap_or_default() == right.query().unwrap_or_default()
}

fn same_resource(issuer: &str, presented: Option<&str>) -> bool {
    let Some(presented) = presented else {
        return true;
    };
    if presented.contains('#') {
        return false;
    }
    Url::parse(presented).is_ok_and(|url| {
        let origin = super::origins::origin(&url);
        format!("{origin}{}", url.path().trim_end_matches('/')) == resource(issuer)
    })
}

/// `uri` with these query parameters set. `None` leaves one alone.
fn with_query(uri: &str, set: &[(&str, Option<&str>)]) -> String {
    let Ok(mut url) = Url::parse(uri) else {
        return uri.to_owned();
    };
    let mut pairs: Params = url.query_pairs().into_owned().collect();
    for (name, value) in set {
        let Some(value) = value else { continue };
        pairs.retain(|(key, _)| key != name);
        pairs.push(((*name).to_owned(), (*value).to_owned()));
    }
    url.query_pairs_mut().clear().extend_pairs(pairs);
    url.into()
}

pub(in crate::services) fn hmac_sha256(key: &[u8; 32], message: &[u8]) -> [u8; 32] {
    let pad = |byte: u8| {
        let mut block = [byte; 64];
        for (slot, key) in block.iter_mut().zip(key) {
            *slot ^= key;
        }
        block
    };
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(message)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

fn pkce_verifies(verifier: &str, challenge: &str) -> bool {
    (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
        && tokens_equal(
            &base64url_encode(&Sha256::digest(verifier.as_bytes())),
            challenge,
        )
}

impl OAuthServer {
    pub(super) fn new(key: [u8; 32]) -> Self {
        Self {
            key,
            codes: Mutex::default(),
        }
    }

    fn sign(&self, body: &str) -> String {
        base64url_encode(&hmac_sha256(
            &self.key,
            format!("client-id.{body}").as_bytes(),
        ))
    }

    /// RFC 7591 registration.
    pub(super) fn register(&self, body: &Value) -> Result<Client, OAuthError> {
        let metadata = || {
            OAuthError(
                "invalid_client_metadata",
                "Client metadata must be a JSON object.".into(),
            )
        };
        let invalid = |message: &str| OAuthError("invalid_redirect_uri", message.into());
        let fields = body.as_object().ok_or_else(metadata)?;
        let name = match fields.get("client_name") {
            None => "",
            Some(name) => name.as_str().ok_or_else(metadata)?.trim(),
        };
        let name = if name.is_empty() { "MCP client" } else { name };
        let name: String = name.chars().take(MAX_CLIENT_NAME_LENGTH).collect();
        let redirect_uris: Vec<String> = match fields.get("redirect_uris") {
            None => Vec::new(),
            Some(uris) => Vec::deserialize(uris).map_err(|_| metadata())?,
        };
        if !(1..=MAX_REDIRECT_URIS).contains(&redirect_uris.len()) {
            return Err(invalid(&format!(
                "Register between 1 and {MAX_REDIRECT_URIS} redirect URIs."
            )));
        }
        if !redirect_uris
            .iter()
            .all(|uri| parse_redirect(uri).is_some())
        {
            return Err(invalid(
                "Redirect URIs must be https, or http on localhost, 127.0.0.1 or [::1].",
            ));
        }
        let payload = json!({"v": 1, "n": name, "r": redirect_uris});
        let body = base64url_encode(payload.to_string().as_bytes());
        let id = format!("{body}.{}", self.sign(&body));
        if id.len() > MAX_CLIENT_ID_LENGTH {
            return Err(invalid(
                "Redirect URIs are too long to fit in an authorization request.",
            ));
        }
        Ok(Client {
            id,
            name,
            redirect_uris,
        })
    }

    fn client(&self, id: &str) -> Option<Client> {
        if id.len() > MAX_CLIENT_ID_LENGTH {
            return None;
        }
        let (body, signature) = id.split_once('.')?;
        if !tokens_equal(signature, &self.sign(body)) {
            return None;
        }
        let payload: ClientPayload = serde_json::from_slice(&base64url_decode(body)?).ok()?;
        (payload.v == 1).then(|| Client {
            id: id.to_owned(),
            name: payload.n,
            redirect_uris: payload.r,
        })
    }

    pub(super) fn check(&self, query: &Params, issuer: &str) -> Result<Request, Refusal> {
        let client = self
            .client(single(query, "client_id").unwrap_or_default())
            .ok_or(Refusal::Page(
                "This sign-in link names an unknown app. Start the sign-in again from it.",
            ))?;
        let redirect_uri = single(query, "redirect_uri")
            .filter(|uri| {
                client
                    .redirect_uris
                    .iter()
                    .any(|registered| redirect_matches(registered, uri))
            })
            .ok_or(Refusal::Page(
                "This sign-in link sends you to an address the app did not register.",
            ))?;
        let state = single(query, "state");
        let fail = |error: &str, description: &str| {
            Refusal::Redirect(with_query(
                redirect_uri,
                &[
                    ("error", Some(error)),
                    ("error_description", Some(description)),
                    ("state", state),
                    ("iss", Some(issuer)),
                ],
            ))
        };
        if single(query, "response_type") != Some("code") {
            return Err(fail(
                "unsupported_response_type",
                "Only response_type=code is supported.",
            ));
        }
        let code_challenge = single(query, "code_challenge")
            .filter(|challenge| {
                single(query, "code_challenge_method") == Some("S256")
                    && challenge.len() == 43
                    && challenge
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
            .ok_or_else(|| {
                fail(
                    "invalid_request",
                    "PKCE with code_challenge_method=S256 is required.",
                )
            })?;
        if query.iter().filter(|(key, _)| key == "resource").count() > 1 {
            return Err(fail("invalid_target", "Send one resource parameter."));
        }
        if !same_resource(issuer, single(query, "resource")) {
            let expected = resource(issuer);
            return Err(fail(
                "invalid_target",
                &format!("This server only issues tokens for {expected}."),
            ));
        }
        Ok(Request {
            redirect_uri: redirect_uri.to_owned(),
            code_challenge: code_challenge.to_owned(),
            state: state.map(str::to_owned),
            issuer: issuer.to_owned(),
            client,
        })
    }

    /// Mints a single-use code and returns the redirect that hands it to the app.
    pub(super) fn approve(
        &self,
        request: &Request,
        permissions: Vec<DaemonPermission>,
        now: i64,
    ) -> std::io::Result<String> {
        let code = base64url_encode(&random_bytes::<32>()?);
        let mut codes = self.codes.lock().unwrap();
        codes.retain(|_, pending| pending.expires_at > now);
        if codes.len() >= MAX_OUTSTANDING_CODES
            && let Some(oldest) = codes
                .iter()
                .min_by_key(|(_, pending)| pending.expires_at)
                .map(|(code, _)| code.clone())
        {
            codes.remove(&oldest);
        }
        codes.insert(
            code.clone(),
            PendingCode {
                client_id: request.client.id.clone(),
                client_name: request.client.name.clone(),
                redirect_uri: request.redirect_uri.clone(),
                code_challenge: request.code_challenge.clone(),
                issuer: request.issuer.clone(),
                permissions,
                expires_at: now + AUTHORIZATION_CODE_TTL_MS,
            },
        );
        Ok(with_query(
            &request.redirect_uri,
            &[
                ("code", Some(&code)),
                ("state", request.state.as_deref()),
                ("iss", Some(&request.issuer)),
            ],
        ))
    }

    pub(super) fn exchange(
        &self,
        form: &Params,
        issuer: &str,
        now: i64,
    ) -> Result<Grant, OAuthError> {
        if single(form, "grant_type") != Some("authorization_code") {
            return Err(OAuthError(
                "unsupported_grant_type",
                "Only authorization_code is supported.".into(),
            ));
        }
        let field = |name| single(form, name).filter(|value| !value.is_empty());
        let (Some(code), Some(redirect_uri), Some(client_id), Some(verifier)) = (
            field("code"),
            field("redirect_uri"),
            field("client_id"),
            field("code_verifier"),
        ) else {
            return Err(OAuthError(
                "invalid_request",
                "code, redirect_uri, client_id and code_verifier are required.".into(),
            ));
        };
        if self.client(client_id).is_none() {
            return Err(OAuthError(
                "invalid_client",
                "The client is unknown.".into(),
            ));
        }
        // A presented code is spent even when a later check fails (RFC 6749 §4.1.2).
        let pending = self.codes.lock().unwrap().remove(code);
        pending
            .filter(|pending| {
                pending.expires_at > now
                    && tokens_equal(&pending.client_id, client_id)
                    && pending.redirect_uri == redirect_uri
                    && pending.issuer == issuer
                    && same_resource(issuer, single(form, "resource"))
                    && pkce_verifies(verifier, &pending.code_challenge)
            })
            .map(|pending| Grant {
                redirect_host: host_of(&pending.redirect_uri),
                client_name: pending.client_name,
                permissions: pending.permissions,
            })
            .ok_or_else(|| {
                OAuthError(
                    "invalid_grant",
                    "The authorization code is invalid or expired.".into(),
                )
            })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::services::mcp_server) const VERIFIER: &str =
        "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    pub(in crate::services::mcp_server) const CHALLENGE: &str =
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    const ISSUER: &str = "https://mcp.example.com";

    fn query(client: &Client, redirect: &str) -> Params {
        [
            ("response_type", "code"),
            ("client_id", client.id.as_str()),
            ("redirect_uri", redirect),
            ("code_challenge", CHALLENGE),
            ("code_challenge_method", "S256"),
            ("state", "a b"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .to_vec()
    }

    fn redirected(refusal: Result<Request, Refusal>) -> String {
        match refusal {
            Err(Refusal::Redirect(to)) => to,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn hmac_matches_rfc_4231() {
        // Test case 1 has a key of 20 bytes, which HMAC pads with zeros.
        let mut key = [0; 32];
        key[..20].fill(0x0b);
        let digest: String = hmac_sha256(&key, b"Hi There")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            digest,
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn an_app_registers_asks_and_exchanges_its_code_once() {
        let server = OAuthServer::new([7; 32]);
        let client = server
            .register(&json!({"client_name":" App ","redirect_uris":["http://localhost/callback"]}))
            .unwrap();
        assert_eq!(client.name, "App");
        // The key alone recognizes the client, so a restart keeps it.
        let server = OAuthServer::new([7; 32]);
        let redirect = "http://localhost:4567/callback";
        let request = server.check(&query(&client, redirect), ISSUER).unwrap();
        assert_eq!(request.redirect_host(), "localhost:4567");
        assert_eq!(
            server.check(&params(request.query().as_bytes()), ISSUER),
            Ok(request.clone())
        );
        let to = server
            .approve(&request, vec![DaemonPermission::DaemonRead], 0)
            .unwrap();
        let answer = params(Url::parse(&to).unwrap().query().unwrap().as_bytes());
        assert_eq!(single(&answer, "state"), Some("a b"));
        assert_eq!(single(&answer, "iss"), Some(ISSUER));
        let form = |verifier: &str| -> Params {
            [
                ("grant_type", "authorization_code"),
                ("code", single(&answer, "code").unwrap()),
                ("redirect_uri", redirect),
                ("client_id", &client.id),
                ("code_verifier", verifier),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .to_vec()
        };
        let grant = server.exchange(&form(VERIFIER), ISSUER, 1).unwrap();
        assert_eq!(grant.permissions, [DaemonPermission::DaemonRead]);
        let again = server.exchange(&form(VERIFIER), ISSUER, 1).unwrap_err();
        assert_eq!(again.0, "invalid_grant");
    }

    #[test]
    fn a_wrong_verifier_spends_the_code() {
        let server = OAuthServer::new([7; 32]);
        let redirect = "https://app.example/cb";
        let client = server
            .register(&json!({"redirect_uris":[redirect]}))
            .unwrap();
        let request = server.check(&query(&client, redirect), ISSUER).unwrap();
        let to = server.approve(&request, Vec::new(), 0).unwrap();
        let answer = params(Url::parse(&to).unwrap().query().unwrap().as_bytes());
        let mut form: Params = [
            ("grant_type", "authorization_code"),
            ("code", single(&answer, "code").unwrap()),
            ("redirect_uri", redirect),
            ("client_id", &client.id),
            ("code_verifier", &"x".repeat(43)),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .to_vec();
        assert_eq!(
            server.exchange(&form, ISSUER, 1).unwrap_err().0,
            "invalid_grant"
        );
        form[4].1 = VERIFIER.into();
        assert_eq!(
            server.exchange(&form, ISSUER, 1).unwrap_err().0,
            "invalid_grant"
        );
    }

    #[test]
    fn untrusted_clients_get_a_page_and_trusted_ones_a_redirect() {
        let server = OAuthServer::new([7; 32]);
        let redirect = "https://app.example/cb?keep=1";
        let client = server
            .register(&json!({"redirect_uris":[redirect]}))
            .unwrap();
        let foreign = OAuthServer::new([8; 32]);
        assert!(matches!(
            foreign.check(&query(&client, redirect), ISSUER),
            Err(Refusal::Page(_))
        ));
        assert!(matches!(
            server.check(&query(&client, "https://app.example:444/cb?keep=1"), ISSUER),
            Err(Refusal::Page(_))
        ));
        let mut plain = query(&client, redirect);
        plain[4].1 = "plain".into();
        let to = redirected(server.check(&plain, ISSUER));
        assert!(to.starts_with("https://app.example/cb?keep=1&error=invalid_request&"));
        let mut elsewhere = query(&client, redirect);
        elsewhere.push(("resource".into(), "https://other.example/mcp".into()));
        assert!(redirected(server.check(&elsewhere, ISSUER)).contains("error=invalid_target"));
    }

    #[test]
    fn a_redirect_uri_is_https_or_loopback_without_a_fragment() {
        let server = OAuthServer::new([7; 32]);
        for uri in [
            "http://app.example/cb",
            "https://app.example/cb#",
            "https://u@app.example/cb",
            "app://cb",
        ] {
            let error = server
                .register(&json!({"redirect_uris":[uri]}))
                .unwrap_err();
            assert_eq!(error.0, "invalid_redirect_uri", "{uri}");
        }
        let error = server.register(&json!({"client_name":1})).unwrap_err();
        assert_eq!(error.0, "invalid_client_metadata");
    }
}
