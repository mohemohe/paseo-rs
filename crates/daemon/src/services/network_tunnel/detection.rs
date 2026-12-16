use crate::integrations::NetworkInterfaces;
use paseo_protocol::{
    ExtraListener, ExtraListenerState, RequiredNullable, TailscaleLockedBy, TailscaleState,
    TailscaleStatus,
};
use std::net::{IpAddr, SocketAddr};

fn shared(ip: IpAddr) -> bool {
    matches!(ip,IpAddr::V4(v) if matches!(v.octets(),[100,64..=127,_,_]))
}
#[derive(Default, Clone)]
pub(super) struct Tailnet {
    pub addresses: Vec<IpAddr>,
    other: Vec<IpAddr>,
}
impl Tailnet {
    pub fn inspect(source: &dyn NetworkInterfaces) -> Self {
        let mut network = Self::default();
        if let Some(ip) = source.detected_ip_override() {
            network.addresses.push(ip);
            return network;
        }
        for interface in source.list() {
            let tail = interface.name.to_ascii_lowercase().starts_with("tailscale")
                || interface.addrs.iter().any(
                    |ip| matches!(ip,IpAddr::V6(v) if v.segments()[..3]==[0xfd7a,0x115c,0xa1e0]),
                );
            let target = if tail {
                &mut network.addresses
            } else {
                &mut network.other
            };
            target.extend(interface.addrs.into_iter().filter(|ip| shared(*ip)));
        }
        network.addresses.retain(|ip| !network.other.contains(ip));
        network
    }
    pub fn matches(&self, address: &str) -> bool {
        address.parse::<SocketAddr>().is_ok_and(|addr| {
            self.addresses.contains(&addr.ip())
                || (shared(addr.ip()) && !self.other.contains(&addr.ip()))
        })
    }
    pub fn status(
        &self,
        main: Option<SocketAddr>,
        overridden: bool,
        local: Option<SocketAddr>,
        extras: &[ExtraListener],
    ) -> TailscaleStatus {
        let ip = self.addresses.first().copied();
        let main_endpoint = main.and_then(|main| {
            if self.addresses.contains(&main.ip()) {
                Some(main)
            } else if main.ip().is_unspecified() {
                ip.map(|ip| SocketAddr::new(ip, main.port()))
            } else {
                None
            }
        });
        let configured = extras.iter().filter(|e| self.matches(&e.address));
        let current = configured.clone().find(|e| {
            e.state == ExtraListenerState::Listening
                && e.address
                    .parse::<SocketAddr>()
                    .is_ok_and(|a| self.addresses.contains(&a.ip()))
        });
        let shown = current.or_else(|| configured.clone().next());
        let locked_by = if overridden {
            Some(TailscaleLockedBy::Launch)
        } else if main.is_none() || main_endpoint.is_some() {
            Some(TailscaleLockedBy::Main)
        } else {
            None
        };
        let state = if main_endpoint.is_some() || current.is_some() {
            TailscaleState::On
        } else if shown.is_some() {
            TailscaleState::Waiting
        } else if ip.is_some() {
            TailscaleState::Off
        } else {
            TailscaleState::Unavailable
        };
        TailscaleStatus {
            ip: RequiredNullable(ip.map(|i| i.to_string())),
            address: RequiredNullable(
                main_endpoint
                    .map(|a| a.to_string())
                    .or_else(|| shown.map(|e| e.address.clone())),
            ),
            state,
            locked_by,
            main_is_socket: main.is_none().then_some(true),
            disconnects_current_connection: Some(
                locked_by.is_none()
                    && local.is_some_and(|addr| {
                        configured.clone().any(|e| e.address.parse() == Ok(addr))
                    }),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::{NetworkInterface, OfflineNetworkInterfaces};
    fn interface(name: &str, ips: &[&str]) -> NetworkInterface {
        NetworkInterface {
            name: name.into(),
            addrs: ips.iter().map(|i| i.parse().unwrap()).collect(),
        }
    }
    #[test]
    fn detects_by_name_or_prefix_and_excludes_other_assignments() {
        let source = OfflineNetworkInterfaces {
            interfaces: vec![
                interface(
                    "Tailscale0",
                    &["100.63.1.1", "100.64.1.1", "100.128.1.1", "100.127.2.1"],
                ),
                interface("utun3", &["fd7a:115c:a1e0::1", "100.72.0.1"]),
                interface("en0", &["100.64.1.1", "100.64.1.2"]),
            ],
            ..Default::default()
        };
        let net = Tailnet::inspect(&source);
        assert_eq!(
            net.addresses
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["100.127.2.1", "100.72.0.1"]
        );
        assert!(!net.matches("100.64.1.2:80"));
        assert!(net.matches("100.64.1.3:80"));
    }
    #[test]
    fn socket_main_locks_tailscale() {
        let mut net = Tailnet::default();
        net.addresses.push("100.101.102.103".parse().unwrap());
        let status = net.status(None, false, None, &[]);
        assert_eq!(status.state, TailscaleState::Off);
        assert!(status.address.0.is_none());
        assert_eq!(status.main_is_socket, Some(true));
        assert_eq!(status.locked_by, Some(TailscaleLockedBy::Main));
        assert_eq!(
            net.status(None, true, None, &[]).locked_by,
            Some(TailscaleLockedBy::Launch)
        );
    }

    #[test]
    fn status_and_locks() {
        let main = "127.0.0.1:80".parse().unwrap();
        let local = "100.64.0.1:80".parse::<SocketAddr>().unwrap();
        let mut net = Tailnet::default();
        let mut extras = [ExtraListener {
            address: local.to_string(),
            state: ExtraListenerState::Listening,
        }];
        assert_eq!(
            net.status(Some(main), false, None, &[]).state,
            TailscaleState::Unavailable
        );
        assert_eq!(
            net.status(Some(main), false, None, &extras).state,
            TailscaleState::Waiting
        );
        net.addresses.push(local.ip());
        assert_eq!(
            net.status(Some(main), false, None, &[]).state,
            TailscaleState::Off
        );
        let status = net.status(Some(main), false, Some(local), &extras);
        assert_eq!(status.state, TailscaleState::On);
        assert_eq!(status.disconnects_current_connection, Some(true));
        assert_eq!(
            net.status(Some(local), false, None, &[]).locked_by,
            Some(TailscaleLockedBy::Main)
        );
        assert_eq!(
            net.status(Some(main), true, None, &[]).locked_by,
            Some(TailscaleLockedBy::Launch)
        );
        extras[0].state = ExtraListenerState::Waiting;
        assert_eq!(
            net.status(Some(main), false, None, &extras).state,
            TailscaleState::Waiting
        );
    }
}
