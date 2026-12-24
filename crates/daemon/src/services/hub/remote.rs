//! What the daemon asks a Hub over HTTP (upstream `DirectHubRelationshipRemote`).
use std::time::Duration;

use paseo_core::http_client::{HttpError, HttpRequest, HttpResponse};
use paseo_protocol::DaemonPermission;
use serde::Deserialize;
use serde_json::json;
use url::Url;

use super::record::{Active, Credential, Pending, Relationship, check_web_socket_url};
use super::same_permissions;

const TIMEOUT: Duration = Duration::from_secs(15);

pub(super) enum EnrollError {
    /// The Hub does not take the token.
    Rejected(u16),
    Failed(String),
}

async fn send(
    method: &'static str,
    origin: &str,
    path: &[&str],
    bearer: &str,
    body: Option<serde_json::Value>,
) -> Result<HttpResponse, String> {
    let mut url = Url::parse(origin).map_err(|error| error.to_string())?;
    url.path_segments_mut()
        .map_err(|()| "Invalid Hub URL".to_owned())?
        .pop_if_empty()
        .extend(path);
    let bearer = bearer.to_owned();
    let sent = tokio::task::spawn_blocking(move || {
        let request = HttpRequest {
            method,
            url: url.as_str(),
            bearer: Some(&bearer),
            body: body.map(|body| body.to_string()),
            timeout: TIMEOUT,
        };
        request.send()
    });
    match sent.await.map_err(|error| error.to_string())? {
        Ok(response) => Ok(response),
        Err(HttpError::TimedOut) => Err("Hub request timed out".to_owned()),
        Err(HttpError::Failed(error)) => Err(error),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Enrolled {
    daemon_id: String,
    permissions: Vec<String>,
    web_socket_url: String,
}

/// Returns where to connect to.
pub(super) async fn enroll(pending: &Pending, hostname: &str) -> Result<String, EnrollError> {
    let own = &pending.relationship;
    let body = json!({
        "daemonId": own.daemon_id,
        "idempotencyKey": own.idempotency_key,
        "hostname": hostname,
        "serverId": pending.identity.server_id,
        "daemonPublicKey": pending.identity.daemon_key_fingerprint,
        "credentialVerifier": super::verifier(&pending.credential.secret),
        "permissions": own.permissions,
    });
    let path = ["api", "daemons", "enroll"];
    let token = &pending.enrollment.token;
    let response = send("POST", &own.hub_origin, &path, token, Some(body))
        .await
        .map_err(EnrollError::Failed)?;
    match response.status {
        status @ (401 | 403) => return Err(EnrollError::Rejected(status)),
        status if !response.ok() => {
            return Err(EnrollError::Failed(format!(
                "Hub enrollment failed ({status})"
            )));
        }
        _ => {}
    }
    let enrolled: Enrolled = serde_json::from_str(&response.body)
        .map_err(|_| EnrollError::Failed("Hub returned a malformed enrollment".to_owned()))?;
    check_web_socket_url(&own.hub_origin, &enrolled.web_socket_url).map_err(EnrollError::Failed)?;
    if enrolled.daemon_id != own.daemon_id
        || !same_permissions(&enrolled.permissions, &own.permissions)
    {
        return Err(EnrollError::Failed(
            "Hub enrollment response did not match the pending relationship".to_owned(),
        ));
    }
    Ok(enrolled.web_socket_url)
}

/// Returns the permissions the Hub names.
pub(super) async fn update_permissions(
    active: &Active,
    permissions: &[DaemonPermission],
) -> Result<Vec<String>, String> {
    #[derive(Deserialize)]
    struct Updated {
        permissions: Vec<String>,
    }
    let own = &active.relationship;
    let path = ["api", "daemons", own.daemon_id.as_str()];
    let body = json!({"permissions": permissions});
    let secret = &active.credential.secret;
    let response = send("PATCH", &own.hub_origin, &path, secret, Some(body)).await?;
    if !response.ok() {
        let status = response.status;
        return Err(format!("Hub permission update failed ({status})"));
    }
    serde_json::from_str(&response.body)
        .map(|updated: Updated| updated.permissions)
        .map_err(|_| "Hub returned a malformed permission update".to_owned())
}

pub(super) async fn revoke(own: &Relationship, credential: &Credential) -> Result<(), String> {
    let path = ["api", "daemons", own.daemon_id.as_str()];
    let response = send("DELETE", &own.hub_origin, &path, &credential.secret, None).await?;
    if response.ok() || matches!(response.status, 401 | 403 | 404) {
        return Ok(());
    }
    Err(format!("Hub revocation failed ({})", response.status))
}
