use super::{AuthMethod, DaemonServices, HandshakeRequest, HeaderValue, HelloAuth};

pub(super) const AUTH_FAILED: u16 = 4401;
const PREFIX: &str = "paseo.bearer.";

pub(super) fn upgrade_credentials(
    request: &HandshakeRequest,
    protected: bool,
) -> (Option<HeaderValue>, Option<String>) {
    let selected = request
        .headers()
        .get_all("Sec-WebSocket-Protocol")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .find(|p| !p.is_empty() && (!protected || p.starts_with(PREFIX)));
    let bearer = request
        .headers()
        .get("Authorization")
        .and_then(|header| header.to_str().ok())
        .and_then(|header| {
            let mut parts = header.split_whitespace();
            match (parts.next(), parts.next(), parts.next()) {
                (Some("Bearer"), Some(token), None) => Some(token),
                _ => None,
            }
        })
        .or_else(|| selected?.strip_prefix(PREFIX));
    (
        selected.and_then(|p| HeaderValue::from_str(p).ok()),
        bearer.map(str::to_owned),
    )
}

pub(crate) async fn verify(candidate: String, hash: &str) -> bool {
    let hash = hash.to_owned();
    tokio::task::spawn_blocking(move || paseo_core::auth::bcrypt_verify(&candidate, &hash))
        .await
        .unwrap_or(false)
}

pub(super) async fn resolve(
    services: &DaemonServices,
    pre_admitted: Option<String>,
    auth: Option<HelloAuth>,
) -> Option<(AuthMethod, Option<String>)> {
    if let Some(hash) = pre_admitted {
        return Some((AuthMethod::HeaderBearer, Some(hash)));
    }
    if let Some(HelloAuth::LocalCredential { token }) = &auth
        && services.matches_local_credential(token)
    {
        return Some((AuthMethod::LocalCredential, None));
    }
    let Some(hash) = services.password.hash() else {
        return Some((AuthMethod::Unprotected, None));
    };
    if let Some(HelloAuth::Password { password }) = auth
        && verify(password, &hash).await
    {
        return Some((AuthMethod::Password, Some(hash)));
    }
    None
}
