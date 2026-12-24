//! How a client learns where to find a daemon (upstream `connection-offer-wire` and the relay
//! parts of `daemon-endpoints`).
use std::fmt;

use base64::Engine as _;
use base64::alphabet;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use url::Url;

pub const DEFAULT_RELAY_ENDPOINT: &str = "relay.paseo.sh:443";
const FRAGMENT: &str = "#offer=";
const CONNECT: &str = "#connect=";

const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Where a daemon waits for its clients.
#[derive(Clone, PartialEq, Eq)]
pub struct Relay {
    pub endpoint: String,
    /// Without it the port tells.
    pub use_tls: Option<bool>,
    /// The name the daemon has at the relay when that is not its server ID.
    pub route_id: Option<String>,
}

/// What pairs a client with a daemon. Whoever has it can connect to an open daemon.
#[derive(Clone, PartialEq, Eq)]
pub struct Offer {
    pub server_id: String,
    pub daemon_public_key_b64: String,
    pub relay: Relay,
    /// Whether the daemon refuses clients without protected security.
    pub protected: bool,
    pub invite: Option<String>,
}

impl fmt::Debug for Offer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Offer").finish_non_exhaustive()
    }
}

/// A `host:port` with nothing around it.
pub fn relay_endpoint(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let (host, port) = raw.rsplit_once(':')?;
    let port: u16 = Some(port)
        .filter(|port| port.len() <= 5 && port.bytes().all(|byte| byte.is_ascii_digit()))?
        .parse()
        .ok()
        .filter(|port| *port != 0)?;
    let valid = match host.strip_prefix('[') {
        Some(rest) => rest
            .strip_suffix(']')?
            .parse::<std::net::Ipv6Addr>()
            .is_ok(),
        None => {
            !host.is_empty()
                && !host.starts_with(['.', '-'])
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        }
    };
    valid.then(|| format!("{host}:{port}"))
}

fn is_route_id(id: &str) -> bool {
    id.strip_prefix("rt-").is_some_and(|id| {
        id.len() == 52 && id.bytes().all(|b| matches!(b, b'a'..=b'z' | b'2'..=b'7'))
    })
}

fn socket_url(
    endpoint: &str,
    tls: bool,
    server_id: &str,
    role: &str,
    connection_id: Option<&str>,
) -> Option<String> {
    let scheme = if tls { "wss" } else { "ws" };
    let mut url = Url::parse(&format!("{scheme}://{endpoint}/ws")).ok()?;
    let mut query = url.query_pairs_mut();
    query.append_pair("serverId", server_id);
    query.append_pair("role", role);
    query.append_pair("v", "2");
    if let Some(id) = connection_id {
        query.append_pair("connectionId", id);
    }
    drop(query);
    Some(url.into())
}

/// Where the daemon waits for clients, or takes over the one with `connection_id`.
pub fn daemon_url(
    endpoint: &str,
    tls: bool,
    server_id: &str,
    connection_id: Option<&str>,
) -> Option<String> {
    let endpoint = relay_endpoint(endpoint)?;
    socket_url(&endpoint, tls, server_id, "server", connection_id)
}

impl Offer {
    /// Reads a pairing link, or a `relay://` address with the password it may have. `None` when
    /// the text is neither.
    pub fn parse(input: &str) -> Option<Result<(Self, Option<String>), &'static str>> {
        let input = input.trim();
        if input.starts_with("relay://") {
            return Some(Self::from_uri(input).ok_or("Invalid relay connection URI"));
        }
        if let Some((_, encoded)) = input.split_once(CONNECT) {
            let uri = percent_decode(encoded);
            return Some(
                uri.and_then(|uri| Self::from_uri(&uri))
                    .ok_or("Invalid relay connection URI"),
            );
        }
        let (_, encoded) = input.split_once(FRAGMENT)?;
        let encoded = encoded.trim();
        if encoded.is_empty() {
            return None;
        }
        let offer = LENIENT
            .decode(encoded.replace('+', "-").replace('/', "_"))
            .ok()
            .and_then(|json| serde_json::from_slice(&json).ok())
            .and_then(|value| Self::from_json(&value))
            .ok_or("Invalid pairing link");
        Some(offer.map(|offer| (offer, None)))
    }

    fn from_json(value: &Value) -> Option<Self> {
        let text = |value: &Value| {
            let text = value.as_str().filter(|text| !text.is_empty());
            text.map(str::to_owned)
        };
        let optional = |value: &Value| match value {
            Value::Null => Some(None),
            value => text(value).map(Some),
        };
        let relay = &value["relay"];
        let route_id = match value["v"].as_f64()? {
            2.0 => None,
            3.0 => Some(text(&relay["routeId"]).filter(|id| is_route_id(id))?),
            _ => return None,
        };
        Some(Self {
            server_id: text(&value["serverId"])?,
            daemon_public_key_b64: text(&value["daemonPublicKeyB64"])?,
            relay: Relay {
                endpoint: relay_endpoint(relay["endpoint"].as_str()?)?,
                use_tls: match &relay["useTls"] {
                    Value::Null => None,
                    value => Some(value.as_bool()?),
                },
                route_id,
            },
            protected: match optional(&value["minimumSecurityMode"])?.as_deref() {
                None => false,
                Some("protected") => true,
                Some(_) => return None,
            },
            invite: optional(&value["invite"])?,
        })
    }

    fn from_uri(input: &str) -> Option<(Self, Option<String>)> {
        let url = Url::parse(input).ok()?;
        if url.scheme() != "relay" || !url.username().is_empty() || url.password().is_some() {
            return None;
        }
        let server_id = percent_decode(url.path().strip_prefix('/')?)?;
        if server_id.is_empty() || server_id.contains('/') {
            return None;
        }
        let one = |name: &str| {
            let mut found = url.query_pairs().filter(|(key, _)| key == name);
            let value = found.next().map(|(_, value)| value.into_owned());
            (found.next().is_none()).then_some(value.filter(|value| !value.is_empty()))
        };
        let route_id = one("route")?;
        if route_id.as_deref().is_some_and(|id| !is_route_id(id)) {
            return None;
        }
        let protected = match one("security")?.as_deref() {
            None => false,
            Some("protected") => true,
            Some(_) => return None,
        };
        let endpoint = format!("{}:{}", url.host_str()?, url.port()?);
        let offer = Self {
            server_id,
            daemon_public_key_b64: one("key")??,
            relay: Relay {
                endpoint: relay_endpoint(&endpoint)?,
                use_tls: Some(one("ssl")?.as_deref() == Some("true")),
                route_id,
            },
            protected,
            invite: one("invite")?,
        };
        Some((offer, one("password")?))
    }

    fn to_json(&self) -> Value {
        let mut offer = json!({
            "v": if self.relay.route_id.is_some() { 3 } else { 2 },
            "serverId": self.server_id,
            "daemonPublicKeyB64": self.daemon_public_key_b64,
            "relay": {"endpoint": self.relay.endpoint},
        });
        if let Some(use_tls) = self.relay.use_tls {
            offer["relay"]["useTls"] = json!(use_tls);
        }
        if let Some(route_id) = &self.relay.route_id {
            offer["relay"]["routeId"] = json!(route_id);
        }
        if self.protected {
            offer["minimumSecurityMode"] = json!("protected");
        }
        if let Some(invite) = &self.invite {
            offer["invite"] = json!(invite);
        }
        offer
    }

    /// The page that opens Paseo paired with the daemon.
    pub fn link(&self, app_base_url: &str) -> String {
        let page = app_base_url.strip_suffix('/').unwrap_or(app_base_url);
        let encoded = URL_SAFE_NO_PAD.encode(self.to_json().to_string());
        format!("{page}/{FRAGMENT}{encoded}")
    }

    /// The `relay://` address, for the command line and saved hosts.
    pub fn uri(&self, password: Option<&str>) -> String {
        let mut url = self.address();
        let mut query = url.query_pairs_mut();
        query.append_pair("key", &self.daemon_public_key_b64);
        if let Some(route_id) = &self.relay.route_id {
            query.append_pair("route", route_id);
        }
        if self.use_tls() {
            query.append_pair("ssl", "true");
        }
        if self.protected {
            query.append_pair("security", "protected");
        }
        if let Some(password) = password {
            query.append_pair("password", password);
        }
        if let Some(invite) = &self.invite {
            query.append_pair("invite", invite);
        }
        drop(query);
        url.into()
    }

    /// The address without what lets one in.
    pub fn description(&self) -> String {
        self.address().into()
    }

    fn address(&self) -> Url {
        let mut url = Url::parse(&format!("relay://{}/", self.relay.endpoint))
            .expect("the endpoint was checked");
        url.path_segments_mut()
            .expect("the address has a host")
            .pop_if_empty()
            .push(&self.server_id);
        url
    }

    fn use_tls(&self) -> bool {
        // Offers from before `useTls` were for the hosted relay.
        self.relay
            .use_tls
            .unwrap_or_else(|| self.relay.endpoint.ends_with(":443"))
    }

    /// Where a client reaches the daemon.
    pub fn client_url(&self) -> String {
        let name = self.relay.route_id.as_ref().unwrap_or(&self.server_id);
        socket_url(&self.relay.endpoint, self.use_tls(), name, "client", None)
            .expect("the endpoint was checked")
    }
}

pub(crate) fn percent_decode(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'%' {
            let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            rest = &tail[2..];
        } else {
            bytes.push(byte);
            rest = tail;
        }
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer() -> Offer {
        Offer {
            server_id: "srv_example".into(),
            daemon_public_key_b64: "q83vASNFZ4mrze8BI0VniavN7wEjRWeJq83vASNFZ4k=".into(),
            relay: Relay {
                endpoint: DEFAULT_RELAY_ENDPOINT.into(),
                use_tls: Some(true),
                route_id: None,
            },
            protected: true,
            invite: None,
        }
    }

    fn read(input: &str) -> Option<(Offer, Option<String>)> {
        Offer::parse(input).and_then(Result::ok)
    }

    #[test]
    fn links_and_addresses_carry_the_offer() {
        let mut offer = offer();
        let link = offer.link("https://app.example/");
        assert!(
            link.starts_with("https://app.example/#offer=eyJ2Ijoy"),
            "{link}"
        );
        assert_eq!(read(&link), Some((offer.clone(), None)));
        assert_eq!(
            offer.uri(None),
            "relay://relay.paseo.sh:443/srv_example?key=q83vASNFZ4mrze8BI0VniavN7wEjRWeJq83vASNFZ4k%3D\
             &ssl=true&security=protected"
        );
        assert_eq!(
            offer.description(),
            "relay://relay.paseo.sh:443/srv_example"
        );
        assert_eq!(
            offer.client_url(),
            "wss://relay.paseo.sh/ws?serverId=srv_example&role=client&v=2"
        );

        offer.invite = Some("paseo_inv_x".into());
        offer.relay.route_id = Some(format!("rt-{}", "a2".repeat(26)));
        let uri = offer.uri(Some("p w&d"));
        assert_eq!(read(&uri), Some((offer.clone(), Some("p w&d".into()))));
        let page: String = url::form_urlencoded::byte_serialize(uri.as_bytes()).collect();
        assert_eq!(
            read(&format!("https://app.example/#connect={page}")),
            read(&uri)
        );
        assert_eq!(
            read(&offer.link("https://app.example")),
            Some((offer.clone(), None))
        );
        assert!(offer.client_url().contains("serverId=rt-a2a2"));
        assert!(!format!("{offer:?}").contains("paseo_inv_x"));
    }

    #[test]
    fn the_port_tells_when_an_old_offer_does_not() {
        let mut offer = offer();
        offer.relay.use_tls = None;
        assert!(offer.client_url().starts_with("wss://"));
        offer.relay.endpoint = "[::1]:8080".into();
        assert_eq!(
            offer.client_url(),
            "ws://[::1]:8080/ws?serverId=srv_example&role=client&v=2"
        );
        assert_eq!(
            daemon_url("127.0.0.1:8080", false, "srv_example", Some("c 1")).as_deref(),
            Some("ws://127.0.0.1:8080/ws?serverId=srv_example&role=server&v=2&connectionId=c+1")
        );
    }

    #[test]
    fn what_is_no_offer_is_refused() {
        for other in [
            "127.0.0.1:6767",
            "https://app.example/",
            "https://app.example/#offer=",
        ] {
            assert!(Offer::parse(other).is_none(), "{other}");
        }
        for broken in [
            "https://app.example/#offer=%",
            "https://app.example/#offer=e30",
            "relay://relay.example/srv?key=k",
            "relay://relay.example:443/?key=k",
            "relay://relay.example:443/srv",
            "relay://u@relay.example:443/srv?key=k",
            "relay://relay.example:443/srv?key=k&security=legacy",
            "relay://relay.example:443/srv?key=k&route=rt-1",
            "relay://relay.example:443/srv?key=k&invite=a&invite=b",
        ] {
            assert!(matches!(Offer::parse(broken), Some(Err(_))), "{broken}");
        }
    }
}
