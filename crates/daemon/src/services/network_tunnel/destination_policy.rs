use paseo_protocol::network_tunnel::CloseReason;
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

type Resolution = Result<Vec<SocketAddr>, (CloseReason, String)>;

fn blocked(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_link_local() || v4.octets() == [100, 100, 100, 200],
        IpAddr::V6(v6) => {
            v6.is_unicast_link_local() || v6 == Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)
        }
    }
}

// Return only concrete socket addresses. The dialer must never look up the name again.
pub(super) async fn resolve(host: &str, port: u16) -> Resolution {
    resolve_with(host, port, |name| async move {
        tokio::net::lookup_host((name, port))
            .await
            .map(Iterator::collect)
    })
    .await
}

async fn resolve_with<F>(host: &str, port: u16, lookup: impl FnOnce(String) -> F) -> Resolution
where
    F: Future<Output = io::Result<Vec<SocketAddr>>>,
{
    use CloseReason::{DnsFailed, PolicyDenied, ProtocolError};

    if port == 0 {
        return Err((ProtocolError, format!("Invalid destination port: {port}")));
    }
    let host = host.trim();
    if host.is_empty() || host.contains('\0') || host.contains(char::is_whitespace) {
        return Err((ProtocolError, "Invalid destination host".into()));
    }
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let literal = host.split_once('%').map_or(host, |(ip, _)| ip);
    let name = if let Ok(ip) = literal.parse::<IpAddr>() {
        if blocked(ip) || (ip.is_ipv4() && literal != host) {
            return Err((
                PolicyDenied,
                format!("Destination address is blocked by daemon tunnel policy: {host}"),
            ));
        }
        if literal == host {
            return Ok(vec![SocketAddr::new(ip, port)]);
        }
        // Let the OS preserve the interface scope of an allowed IPv6 literal.
        host.to_owned()
    } else {
        host.trim_end_matches('.').to_lowercase()
    };
    if matches!(name.as_str(), "metadata.google.internal" | "metadata.goog")
        || name.ends_with(".metadata.google.internal")
        || name.ends_with(".metadata.goog")
    {
        return Err((
            PolicyDenied,
            format!("Destination hostname is blocked by daemon tunnel policy: {name}"),
        ));
    }
    let addresses = match lookup(name.clone()).await {
        Ok(addrs) if !addrs.is_empty() => addrs,
        _ if name == "localhost" || name.ends_with(".localhost") => {
            return Ok(vec![SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port)]);
        }
        Ok(_) => return Err((DnsFailed, format!("No DNS records found for {name}"))),
        Err(error) => return Err((DnsFailed, format!("Failed to resolve {name}: {error}"))),
    };
    // Reject the entire answer if even one record points to a blocked address.
    if let Some(address) = addresses.iter().map(SocketAddr::ip).find(|ip| blocked(*ip)) {
        return Err((
            PolicyDenied,
            format!("Destination {name} resolved to blocked address {address}"),
        ));
    }
    Ok(addresses)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn no_lookup(host: String) -> io::Result<Vec<SocketAddr>> {
        panic!("unexpected lookup of {host}");
    }

    #[tokio::test]
    async fn denies_link_local_and_metadata_before_lookup() {
        for host in [
            "169.254.169.254",
            "169.254.0.1",
            "169.254.255.255",
            "100.100.100.200",
            "fe80::1",
            "FE80::abcd:1234",
            "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "fe80::1%eth0",
            "[fe80::1%eth0]",
            "fd00:ec2::254",
            "fd00:0ec2:0000:0000:0000:0000:0000:0254",
            "::ffff:169.254.169.254",
            "::ffff:a9fe:a9fe",
            "0:0:0:0:0:ffff:a9fe:a9fe",
            "::ffff:100.100.100.200",
            "::ffff:6464:64c8",
            "metadata.google.internal",
            "METADATA.GOOGLE.INTERNAL.",
            "sub.metadata.google.internal",
            "metadata.goog",
            "metadata.goog.",
            "sub.metadata.goog..",
        ] {
            let (reason, message) = resolve_with(host, 80, no_lookup).await.unwrap_err();
            assert_eq!(reason, CloseReason::PolicyDenied, "{host}");
            assert!(message.contains("blocked"));
        }
    }

    #[tokio::test]
    async fn allows_loopback_private_and_public_ips_without_lookup() {
        for host in [
            "127.0.0.1",
            "127.0.0.2",
            "::1",
            "::ffff:127.0.0.1",
            "10.0.0.5",
            "192.168.1.10",
            "172.16.0.1",
            "93.184.216.34",
            "2606:2800:220:1:248:1893:25c8:1946",
            "fc00::1",
            "fd00:ec2::253",
            "100.100.100.201",
            "169.253.255.255",
            "169.255.0.1",
        ] {
            assert_eq!(
                resolve_with(host, 443, no_lookup).await.unwrap(),
                [SocketAddr::new(host.parse().unwrap(), 443)]
            );
        }
        assert_eq!(
            resolve_with(" [::1] ", 5173, no_lookup).await.unwrap(),
            ["[::1]:5173".parse::<SocketAddr>().unwrap()]
        );
    }

    #[tokio::test]
    async fn rejects_invalid_destinations() {
        for (host, port) in [
            ("", 80),
            ("  ", 80),
            ("a b", 80),
            ("a\0b", 80),
            ("localhost", 0),
        ] {
            assert_eq!(
                resolve_with(host, port, no_lookup).await.unwrap_err().0,
                CloseReason::ProtocolError
            );
        }
    }

    #[tokio::test]
    async fn validates_every_record_in_one_lookup() {
        let good: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let bad: SocketAddr = "[::ffff:169.254.169.254]:443".parse().unwrap();
        let result = resolve_with(" Example.TEST.. ", 443, |name| async move {
            assert_eq!(name, "example.test");
            Ok(vec![good])
        })
        .await;
        assert_eq!(result.unwrap(), [good]);
        let mixed = resolve_with("rebind.attacker.test", 443, |_| async {
            Ok(vec![good, bad])
        })
        .await;
        assert_eq!(mixed.unwrap_err().0, CloseReason::PolicyDenied);
    }

    #[tokio::test]
    async fn only_localhost_names_fall_back_to_loopback() {
        let failure = |_| async { Err(io::Error::other("ENOTFOUND")) };
        let loopback: SocketAddr = "127.0.0.1:6768".parse().unwrap();
        assert_eq!(
            resolve_with("web.localhost", 6768, failure).await.unwrap(),
            [loopback]
        );
        assert_eq!(
            resolve_with("LOCALHOST.", 6768, |_| async { Ok(vec![]) })
                .await
                .unwrap(),
            [loopback]
        );
        let (reason, message) = resolve_with("does-not-exist.invalid", 80, failure)
            .await
            .unwrap_err();
        assert_eq!(reason, CloseReason::DnsFailed);
        assert!(message.contains("ENOTFOUND"));
        assert_eq!(
            resolve_with("notlocalhost", 80, |_| async { Ok(vec![]) })
                .await
                .unwrap_err()
                .0,
            CloseReason::DnsFailed
        );
    }
}
