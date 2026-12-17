use super::{AuthMethod, DaemonServices, HandshakeRequest, HeaderValue, HelloAuth};

pub(super) const THROTTLED: (u16, &str) = (1013, "Too many password attempts");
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

pub(super) async fn resolve(
    services: &DaemonServices,
    pre_admitted: Option<String>,
    auth: Option<HelloAuth>,
) -> Result<Option<(AuthMethod, Option<String>)>, crate::services::password::Throttled> {
    if let Some(hash) = pre_admitted {
        return Ok(Some((AuthMethod::HeaderBearer, Some(hash))));
    }
    if let Some(HelloAuth::LocalCredential { token }) = &auth
        && services.matches_local_credential(token)
    {
        return Ok(Some((AuthMethod::LocalCredential, None)));
    }
    let Some(hash) = services.password.hash() else {
        return Ok(Some((AuthMethod::Unprotected, None)));
    };
    if let Some(HelloAuth::Password { password }) = auth
        && services.password.verify(password, &hash).await?
    {
        return Ok(Some((AuthMethod::Password, Some(hash))));
    }
    Ok(None)
}
