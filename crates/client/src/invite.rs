//! The links an invitation is handed over with (upstream `invite-links`).
use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use serde_json::Value;

use crate::{DaemonTransport, parse_daemon_endpoint};

const OFFER_FRAGMENT: &str = "#offer=";

/// The link that connects with the token. An address only this machine can reach gets none.
pub fn direct_invite_link(listen: &str, token: &str) -> Option<String> {
    let endpoint = parse_daemon_endpoint(listen).ok()?;
    let DaemonTransport::Tcp {
        authority,
        path,
        tls,
    } = endpoint.transport
    else {
        return None;
    };
    if endpoint.local || path != "/ws" {
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => (host, port),
        _ => (authority.as_str(), if tls { "443" } else { "80" }),
    };
    let address = host.trim_matches(['[', ']']);
    if let Ok(ip) = address.parse::<std::net::IpAddr>() {
        let ip = ip.to_canonical();
        if ip.is_unspecified() || ip.is_loopback() {
            return None;
        }
    }
    let ssl = if tls { "ssl=true&" } else { "" };
    Some(format!("tcp://{host}:{port}?{ssl}invite={token}"))
}

/// The page that opens Paseo already paired through the relay, from the daemon's pairing page.
pub fn relay_invite_link(pairing_url: &str, token: &str) -> Option<String> {
    let (page, encoded) = pairing_url.trim().split_once(OFFER_FRAGMENT)?;
    let mut offer: Value = serde_json::from_slice(&decode(encoded.trim())?).ok()?;
    offer.as_object_mut()?.insert("invite".into(), token.into());
    let encoded = URL_SAFE_NO_PAD.encode(offer.to_string());
    Some(format!("{page}{OFFER_FRAGMENT}{encoded}"))
}

fn decode(encoded: &str) -> Option<Vec<u8>> {
    let encoded = encoded.replace('+', "-").replace('/', "_");
    let engine = if encoded.ends_with('=') {
        URL_SAFE
    } else {
        URL_SAFE_NO_PAD
    };
    engine.decode(encoded).ok()
}

/// The invitation a pasted link carries.
pub fn invite_of_link(link: &str) -> Option<String> {
    let link = link.trim();
    if let Some((_, encoded)) = link.split_once(OFFER_FRAGMENT) {
        let offer: Value = serde_json::from_slice(&decode(encoded.trim())?).ok()?;
        return offer["invite"].as_str().map(str::to_owned);
    }
    parse_daemon_endpoint(link).ok()?.invite
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_address_others_can_reach_gets_a_link() {
        let link = |listen: &str| direct_invite_link(listen, "paseo_inv_x");
        assert_eq!(
            link("192.168.1.4:6767").as_deref(),
            Some("tcp://192.168.1.4:6767?invite=paseo_inv_x")
        );
        assert_eq!(
            link("wss://daemon.example").as_deref(),
            Some("tcp://daemon.example:443?ssl=true&invite=paseo_inv_x")
        );
        assert_eq!(
            link("tcp://[2001:db8::1]:6767").as_deref(),
            Some("tcp://[2001:db8::1]:6767?invite=paseo_inv_x")
        );
        for hidden in [
            "127.0.0.1:6767",
            "localhost:6767",
            "0.0.0.0:6767",
            "[::]:6767",
            "[::ffff:127.0.0.1]:6767",
            "/tmp/paseo.sock",
            "ssh://host",
            "wss://daemon.example/behind/a/proxy",
        ] {
            assert_eq!(link(hidden), None, "{hidden}");
        }
        assert_eq!(
            invite_of_link(&link("192.168.1.4:6767").unwrap()).as_deref(),
            Some("paseo_inv_x")
        );
        assert_eq!(invite_of_link("192.168.1.4:6767"), None);
        assert_eq!(
            invite_of_link("relay://relay.example:443/srv?key=k&invite=paseo_inv_x").as_deref(),
            Some("paseo_inv_x")
        );
    }

    #[test]
    fn a_relay_offer_carries_the_invitation() {
        let offer = r#"{"v":2,"serverId":"s","daemonPublicKeyB64":"k","relay":{"endpoint":"r"}}"#;
        let page = format!(
            "https://app.example/#offer={}",
            URL_SAFE_NO_PAD.encode(offer)
        );
        let link = relay_invite_link(&page, "paseo_inv_x").unwrap();
        assert!(link.starts_with("https://app.example/#offer="), "{link}");
        assert_eq!(invite_of_link(&link).as_deref(), Some("paseo_inv_x"));
        assert_eq!(invite_of_link(&page), None);
        assert_eq!(relay_invite_link("https://app.example/", "x"), None);
        assert_eq!(relay_invite_link("https://app.example/#offer=%", "x"), None);
    }
}
