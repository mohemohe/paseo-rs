use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use paseo_core::auth::random_bytes;
use paseo_core::device_key;
use paseo_protocol::{
    ClientType, HelloDevice, InviteToken, WSInboundMessage, WSOutboundMessage,
    device_auth_transcript,
};
use serde_json::json;

use super::{
    AuthMethod, DaemonServices, HandshakeRequest, HeaderValue, HelloAuth, Limits, Refusal,
    SessionAdmission,
};
use crate::services::access::session::{check, publish, run};
use crate::services::access::{Access, AccessError, Device, Principal, SignIn};
use crate::services::plugin::caller::Caller;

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

/// Who a connection turned out to be. `hash` is the password it was checked against.
pub(super) struct Admitted {
    pub(super) method: AuthMethod,
    pub(super) principal: Principal,
    pub(super) hash: Option<String>,
}

pub(super) enum Denied {
    Throttled,
    /// `offered` is how the client tried to sign in.
    Refused {
        refusal: Box<Refusal>,
        offered: &'static str,
    },
    Failed,
}

impl Denied {
    pub(super) fn refused(reason: &str, message: impl Into<String>, offered: &'static str) -> Self {
        let refusal = Box::new(Refusal {
            reason: reason.to_owned(),
            message: Some(message.into()),
            action: None,
        });
        Self::Refused { refusal, offered }
    }

    fn password(supplied: bool) -> Self {
        let (reason, message) = if supplied {
            ("incorrect_password", "Incorrect password")
        } else {
            ("password_required", "Daemon password required")
        };
        Self::refused(reason, message, "password")
    }
}

/// What a hello offers besides the key of its device.
pub(super) struct Offer {
    /// The hash that the token of the upgrade request matched.
    pub(super) pre_admitted: Option<String>,
    pub(super) auth: Option<HelloAuth>,
    pub(super) invite: Option<InviteToken>,
}

/// The headers of the request, as plugins read them.
pub(super) fn headers(request: &HandshakeRequest) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::<String, String>::new();
    for (name, value) in request.headers() {
        // Node reads headers as Latin-1.
        let value: String = value.as_bytes().iter().map(|byte| *byte as char).collect();
        headers
            .entry(name.as_str().to_owned())
            .and_modify(|own| *own = format!("{own}, {value}"))
            .or_insert(value);
    }
    headers
}

/// Asks the plugins who a connection is (upstream `tryPluginAccessAuthenticator`). `None` leaves
/// it to the ways to sign in of the host.
pub(super) async fn authenticate(
    services: &Arc<DaemonServices>,
    connection: &SessionAdmission,
    endpoint: Option<SocketAddr>,
    (client_id, client_type): (&str, ClientType),
    auth: Option<&HelloAuth>,
) -> Result<Option<(Admitted, Limits)>, Denied> {
    let mut asked = json!({
        "peer": match connection.peer_ip {
            None => "local_ipc",
            Some(ip) if ip.is_loopback() => "loopback",
            Some(_) => "external",
        },
        "headers": connection.headers,
        "clientId": client_id,
        "clientType": client_type,
    });
    if let Some(ip) = connection.peer_ip {
        asked["remoteAddress"] = json!(ip);
    }
    for (name, header) in [
        ("host", "host"),
        ("origin", "origin"),
        ("userAgent", "user-agent"),
    ] {
        if let Some(value) = connection.headers.get(header) {
            asked[name] = json!(value);
        }
    }
    let explicit = matches!(auth, Some(HelloAuth::Plugin { .. }));
    if explicit {
        asked["auth"] = json!(auth);
    }
    let answer = services
        .plugin
        .authenticate(&services.network, endpoint, asked)
        .await
        .map_err(|refusal| Denied::Refused {
            refusal: Box::new(refusal),
            offered: "plugin",
        })?;
    let Some((identity, limits)) = answer else {
        if explicit {
            let message = "No authenticator accepted plugin credentials";
            return Err(Denied::refused("auth_required", message, "plugin"));
        }
        return Ok(None);
    };
    let access = &services.password.access;
    let (account_id, changes) = run(access, move |access| access.authenticated(identity))
        .await
        .map_err(|error| match error.code {
            "access_error" => Denied::Failed,
            code => Denied::refused(code, error.message, "plugin"),
        })?;
    publish(&services.password, Caller::system(), None, &changes);
    let admitted = Admitted {
        method: AuthMethod::PluginAccount,
        principal: Principal {
            account_id,
            device: None,
        },
        hash: None,
    };
    Ok(Some((admitted, limits)))
}

/// Upstream `resolveHello`. `device` proved its key.
pub(super) async fn resolve(
    services: &Arc<DaemonServices>,
    offer: Offer,
    device: Option<Device>,
) -> Result<Admitted, Denied> {
    let Offer {
        pre_admitted,
        auth,
        invite,
    } = offer;
    let admitted = |method, principal, hash| {
        Ok(Admitted {
            method,
            principal,
            hash,
        })
    };
    // A client may repeat the password in the hello to have its device enrolled.
    if let Some(hash) = pre_admitted
        && !(device.is_some() && matches!(auth, Some(HelloAuth::Password { .. })))
    {
        let owner = Principal::owner(device);
        return admitted(AuthMethod::HeaderBearer, owner, Some(hash));
    }
    if let Some(HelloAuth::LocalCredential { token }) = &auth
        && services.matches_local_credential(token)
    {
        return admitted(AuthMethod::LocalCredential, Principal::owner(None), None);
    }
    if let Some(InviteToken(token)) = invite {
        return redeem(services, token, device).await;
    }
    let access = &services.password.access;
    let supplied = auth.is_some();
    let mut refused = None;
    if let Some(device) = &device {
        let key = device.public_key_b64.clone();
        match blocking(access, move |access| access.sign_in(&key)).await? {
            SignIn::Unknown => {}
            SignIn::Admitted { account_id } => {
                let hash = services.password.hash();
                if supplied && let Some(hash) = &hash {
                    verify(services, auth, hash).await?;
                }
                let principal = Principal {
                    account_id,
                    device: Some(device.clone()),
                };
                return admitted(AuthMethod::DeviceKey, principal, None);
            }
            // Whoever knows the password may enroll the device again.
            SignIn::Revoked(error) => refused = Some(error),
        }
    }
    let hash = services.password.hash();
    if let Some(error) = refused.filter(|_| hash.is_none() || !supplied) {
        return Err(Denied::refused(error.code, error.message, "device_key"));
    }
    if let Some(hash) = hash {
        verify(services, auth, &hash).await?;
        if let Some(device) = device.clone() {
            blocking(access, move |access| access.enroll_owner(&device)).await?;
        }
        return admitted(AuthMethod::Password, Principal::owner(device), Some(hash));
    }
    if access.is_protected() {
        let offered = if device.is_some() {
            "device_key"
        } else {
            "unprotected"
        };
        let message = "Daemon requires authentication";
        return Err(Denied::refused("auth_required", message, offered));
    }
    admitted(AuthMethod::Unprotected, Principal::owner(device), None)
}

async fn verify(
    services: &DaemonServices,
    auth: Option<HelloAuth>,
    hash: &str,
) -> Result<(), Denied> {
    let supplied = auth.is_some();
    if let Some(HelloAuth::Password { password }) = auth {
        match services.password.verify(password, hash).await {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(_) => return Err(Denied::Throttled),
        }
    }
    Err(Denied::password(supplied))
}

async fn redeem(
    services: &Arc<DaemonServices>,
    token: String,
    device: Option<Device>,
) -> Result<Admitted, Denied> {
    let refused = |reason: &str, message: String| Denied::refused(reason, message, "invite");
    let Some(device) = device else {
        return Err(refused(
            "invalid_invite",
            "Device authentication is required to redeem an invitation".to_owned(),
        ));
    };
    let access = &services.password.access;
    let asked = token.clone();
    if let Some(pending) = blocking(access, move |access| access.invited(&asked)).await? {
        let asked = json!({
            "kind": "redeem",
            "targetKind": pending.kind,
            "targetAccountId": pending.account_id,
        });
        check(services, "access.invitation.before", asked)
            .await
            .map_err(|error| refused("auth_required", error.message))?;
    }
    let own = device.clone();
    let (account_id, changes) = run(access, move |access| access.redeem(&token, &own))
        .await
        .map_err(|error| match error.code {
            "access_error" => Denied::Failed,
            code => refused(code, error.message),
        })?;
    publish(&services.password, Caller::system(), None, &changes);
    Ok(Admitted {
        method: AuthMethod::DeviceKey,
        principal: Principal {
            account_id,
            device: Some(device),
        },
        hash: None,
    })
}

/// [`run`] for work that is only refused when the database fails.
async fn blocking<T: Send + 'static>(
    access: &Arc<Access>,
    work: impl FnOnce(&Access) -> Result<T, AccessError> + Send + 'static,
) -> Result<T, Denied> {
    run(access, work).await.map_err(|_| Denied::Failed)
}

/// What a device was asked to sign, and the hello that waits for it.
pub(super) struct Challenge {
    pub(super) hello: WSInboundMessage,
    pub(super) device: Device,
    nonce: String,
}

impl Challenge {
    /// The error is the refusal of a key that no device can have.
    pub(super) fn new(
        hello: WSInboundMessage,
        device: &HelloDevice,
        client_type: ClientType,
        able: bool,
    ) -> Result<Self, Denied> {
        let refused = |message: &str| Denied::refused("invalid_credential", message, "device_key");
        if !able {
            return Err(refused(
                "device_auth capability is required when sending device credentials",
            ));
        }
        if !device_key::is_public_key_b64(&device.public_key_b64) {
            return Err(refused("Invalid device public key"));
        }
        let client_type = json!(client_type).as_str().unwrap_or_default().to_owned();
        let label = device.label.as_ref();
        let nonce: [u8; 32] = random_bytes().map_err(|_| Denied::Failed)?;
        Ok(Self {
            hello,
            device: Device {
                public_key_b64: device.public_key_b64.clone(),
                label: label
                    .and_then(|label| crate::services::clients::clean(label.as_str()))
                    .unwrap_or_else(|| client_type.clone()),
                client_type,
            },
            nonce: crate::services::upload::base64_encode(&nonce),
        })
    }

    pub(super) fn frame(&self, services: &DaemonServices) -> WSOutboundMessage {
        WSOutboundMessage::HelloChallenge {
            nonce: self.nonce.clone(),
            daemon_public_key_b64: services.password.access.daemon_key.clone(),
            server_id: Some(services.server_info().server_id.as_str().to_owned()),
        }
    }

    pub(super) fn answered(&self, services: &DaemonServices, signature_b64: &str) -> bool {
        let signed = device_auth_transcript(
            services.server_info().server_id.as_str(),
            &services.password.access.daemon_key,
            &self.nonce,
        );
        device_key::verify_b64(&self.device.public_key_b64, &signed, signature_b64)
    }
}
