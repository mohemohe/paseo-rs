//! Host classification for routing browser proxy connections.

/// upstream isLoopbackHost と同じ: trim・ASCII 小文字化・`[ ]` 除去のあと、
/// `"localhost"` / `"*.localhost"` / `"::1"` / IPv4 127.0.0.0/8（4 オクテットの 10 進表記）なら true。
pub fn is_loopback_host(host: &str) -> bool {
    let normalized = host.trim().to_ascii_lowercase();
    let normalized = normalized.strip_prefix('[').unwrap_or(&normalized);
    let normalized = normalized.strip_suffix(']').unwrap_or(normalized);
    if normalized.is_empty() {
        return false;
    }
    normalized == "localhost"
        || normalized.ends_with(".localhost")
        || normalized == "::1"
        || is_ipv4_loopback(normalized)
}

fn is_ipv4_loopback(host: &str) -> bool {
    let mut parts = host.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    if first != "127" {
        return false;
    }
    let mut count = 0;
    for part in parts {
        count += 1;
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        match part.parse::<u16>() {
            Ok(value) if value <= 255 => {}
            _ => return false,
        }
    }
    count == 3
}

/// Upstream `isLoopbackBrowserUrl`: an HTTP(S) URL whose hostname is loopback.
pub fn is_loopback_browser_url(url: &str) -> bool {
    paseo_core::http_url::parse_http_url(url)
        .ok()
        .and_then(|url| url.host_str().map(is_loopback_host))
        .unwrap_or(false)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostBrowserFeatures {
    pub network_tunnel: bool,
    pub routed_network_tunnel: bool,
}

impl HostBrowserFeatures {
    pub fn from_feature_set(features: &std::collections::BTreeSet<String>) -> Self {
        Self {
            network_tunnel: features.contains("networkTunnel"),
            routed_network_tunnel: features.contains("routedNetworkTunnel"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostBrowserConnectionState {
    Online,
    Connecting,
    Offline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteBrowserSupport {
    Supported,
    DaemonUpdateRequired,
    HostConnecting,
    HostOffline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostBrowserRouting {
    Local,
    Remote { support: RemoteBrowserSupport },
}

impl HostBrowserRouting {
    pub fn is_remote_supported(self) -> bool {
        matches!(
            self,
            Self::Remote {
                support: RemoteBrowserSupport::Supported
            }
        )
    }
}

/// The managing daemon that a routed host's tunnel runs through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoutedOrigin {
    pub state: HostBrowserConnectionState,
    pub features: Option<HostBrowserFeatures>,
    /// Whether the origin has a connection target this desktop can dial.
    pub target_available: bool,
}

fn unavailable_routing(state: HostBrowserConnectionState) -> Option<RemoteBrowserSupport> {
    match state {
        HostBrowserConnectionState::Online => None,
        HostBrowserConnectionState::Connecting => Some(RemoteBrowserSupport::HostConnecting),
        HostBrowserConnectionState::Offline => Some(RemoteBrowserSupport::HostOffline),
    }
}

/// Upstream `classifyRoutedHost`: a host reached through another daemon is routed only while
/// both daemons are online and advertise `networkTunnel` / `routedNetworkTunnel`.
pub fn classify_routed_host(
    host_state: HostBrowserConnectionState,
    host_features: Option<HostBrowserFeatures>,
    origin: Option<RoutedOrigin>,
) -> HostBrowserRouting {
    if let Some(support) = unavailable_routing(host_state) {
        return HostBrowserRouting::Remote { support };
    }
    let Some(origin) = origin else {
        return HostBrowserRouting::Remote {
            support: RemoteBrowserSupport::HostOffline,
        };
    };
    if let Some(support) = unavailable_routing(origin.state) {
        return HostBrowserRouting::Remote { support };
    }
    // COMPAT(routedNetworkTunnel): both daemons must pass tunnel_hello through the host channel.
    if host_features
        .is_none_or(|features| !features.network_tunnel || !features.routed_network_tunnel)
        || origin
            .features
            .is_none_or(|features| !features.routed_network_tunnel)
    {
        return HostBrowserRouting::Remote {
            support: RemoteBrowserSupport::DaemonUpdateRequired,
        };
    }
    if !origin.target_available {
        return HostBrowserRouting::Remote {
            support: RemoteBrowserSupport::HostOffline,
        };
    }
    HostBrowserRouting::Remote {
        support: RemoteBrowserSupport::Supported,
    }
}

/// Upstream `shouldOpenUrlInProxiedWorkspaceBrowser` for the desktop app: only loopback URLs
/// on a supported remote host open in a proxied workspace browser tab.
pub fn should_open_url_in_proxied_workspace_browser(
    url: &str,
    routing: HostBrowserRouting,
) -> bool {
    is_loopback_browser_url(url) && routing.is_remote_supported()
}

#[cfg(test)]
mod tests {
    use super::*;
    use HostBrowserConnectionState::*;

    const CAPABLE: HostBrowserFeatures = HostBrowserFeatures {
        network_tunnel: true,
        routed_network_tunnel: true,
    };
    const ORIGIN: RoutedOrigin = RoutedOrigin {
        state: Online,
        features: Some(CAPABLE),
        target_available: true,
    };

    #[test]
    fn browser_proxy_classify_tests_is_loopback_host_true() {
        for host in [
            "localhost",
            "LOCALHOST",
            "foo.localhost",
            "api.v2.localhost",
            "[::1]",
            "::1",
            "127.0.0.1",
            "127.0.0.2",
            "127.255.0.9",
            "  localhost  ",
        ] {
            assert!(is_loopback_host(host), "{host:?} should be loopback");
        }
    }

    #[test]
    fn browser_proxy_classify_tests_is_loopback_host_false() {
        for host in [
            "0.0.0.0",
            "::ffff:127.0.0.1",
            "127.1",
            "127.0.0.256",
            "127.0.0",
            "127.0.0.1.1",
            "example.com",
            "10.0.0.1",
            "192.168.1.5",
            "localhost.example",
            "localhost.example.com",
            "",
            "[]",
        ] {
            assert!(!is_loopback_host(host), "{host:?} should not be loopback");
        }
    }

    #[test]
    fn browser_proxy_classify_tests_is_loopback_browser_url() {
        for url in [
            "http://localhost:5173",
            "https://app.localhost:6767/dashboard",
            "http://127.0.0.1:3000/api",
            "http://[::1]:8080",
            "HTTPS://LocalHost:8080/",
        ] {
            assert!(is_loopback_browser_url(url), "{url:?} should be loopback");
        }
        for url in [
            "https://github.com/getpaseo/paseo",
            "http://10.0.0.5:3000",
            "http://0.0.0.0:3000",
            "ws://localhost:3000",
            "not-a-url",
            "ftp://localhost/",
        ] {
            assert!(
                !is_loopback_browser_url(url),
                "{url:?} should not be loopback"
            );
        }
    }

    #[test]
    fn browser_proxy_classify_tests_should_open_url_in_proxied_workspace_browser() {
        let supported = classify_routed_host(Online, Some(CAPABLE), Some(ORIGIN));
        assert!(supported.is_remote_supported());
        assert!(should_open_url_in_proxied_workspace_browser(
            "http://localhost:5173",
            supported
        ));
        assert!(!should_open_url_in_proxied_workspace_browser(
            "https://github.com/getpaseo/paseo",
            supported
        ));
        let old = classify_routed_host(
            Online,
            Some(HostBrowserFeatures {
                network_tunnel: true,
                routed_network_tunnel: false,
            }),
            Some(ORIGIN),
        );
        assert_eq!(
            old,
            HostBrowserRouting::Remote {
                support: RemoteBrowserSupport::DaemonUpdateRequired
            }
        );
        assert!(!should_open_url_in_proxied_workspace_browser(
            "http://localhost:5173",
            old
        ));
        assert!(!should_open_url_in_proxied_workspace_browser(
            "http://localhost:5173",
            HostBrowserRouting::Local
        ));
    }

    #[test]
    fn browser_proxy_classify_tests_classify_routed_host_follows_connection_and_features() {
        // Online capable host through a local origin is supported.
        assert_eq!(
            classify_routed_host(Online, Some(CAPABLE), Some(ORIGIN)),
            HostBrowserRouting::Remote {
                support: RemoteBrowserSupport::Supported
            }
        );
        // The routed host's own connection status comes first.
        assert_eq!(
            classify_routed_host(Connecting, Some(CAPABLE), Some(ORIGIN)),
            HostBrowserRouting::Remote {
                support: RemoteBrowserSupport::HostConnecting
            }
        );
        assert_eq!(
            classify_routed_host(Offline, Some(CAPABLE), Some(ORIGIN)),
            HostBrowserRouting::Remote {
                support: RemoteBrowserSupport::HostOffline
            }
        );
        // A missing origin is offline; an unavailable origin is followed.
        assert_eq!(
            classify_routed_host(Online, Some(CAPABLE), None),
            HostBrowserRouting::Remote {
                support: RemoteBrowserSupport::HostOffline
            }
        );
        for (state, support) in [
            (Connecting, RemoteBrowserSupport::HostConnecting),
            (Offline, RemoteBrowserSupport::HostOffline),
        ] {
            let origin = RoutedOrigin { state, ..ORIGIN };
            assert_eq!(
                classify_routed_host(Online, Some(CAPABLE), Some(origin)),
                HostBrowserRouting::Remote { support }
            );
        }
        // Both daemons must advertise the routed tunnel feature.
        let old = HostBrowserRouting::Remote {
            support: RemoteBrowserSupport::DaemonUpdateRequired,
        };
        for (host, origin) in [
            (
                Some(HostBrowserFeatures {
                    network_tunnel: true,
                    routed_network_tunnel: false,
                }),
                ORIGIN,
            ),
            (
                Some(HostBrowserFeatures {
                    network_tunnel: false,
                    routed_network_tunnel: true,
                }),
                ORIGIN,
            ),
            (None, ORIGIN),
            (
                Some(CAPABLE),
                RoutedOrigin {
                    features: None,
                    ..ORIGIN
                },
            ),
            (
                Some(CAPABLE),
                RoutedOrigin {
                    features: Some(HostBrowserFeatures {
                        network_tunnel: true,
                        routed_network_tunnel: false,
                    }),
                    ..ORIGIN
                },
            ),
        ] {
            assert_eq!(classify_routed_host(Online, host, Some(origin)), old);
        }
        // An origin without a reachable target is offline.
        assert_eq!(
            classify_routed_host(
                Online,
                Some(CAPABLE),
                Some(RoutedOrigin {
                    target_available: false,
                    ..ORIGIN
                })
            ),
            HostBrowserRouting::Remote {
                support: RemoteBrowserSupport::HostOffline
            }
        );
    }
}
