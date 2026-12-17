//! Shared, verifying TLS client configuration.
use std::io;
use std::sync::{Arc, Mutex};

use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::ServerName;

/// Verify servers against system roots or SSL_CERT_FILE / SSL_CERT_DIR.
/// Cache only successful loads so an unavailable store can be retried.
pub fn client_config() -> io::Result<Arc<ClientConfig>> {
    static CONFIG: Mutex<Option<Arc<ClientConfig>>> = Mutex::new(None);
    let mut cached = CONFIG.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(config) = cached.as_ref() {
        return Ok(config.clone());
    }
    let loaded = rustls_native_certs::load_native_certs();
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(loaded.certs);
    if roots.is_empty() {
        let detail = loaded
            .errors
            .first()
            .map(|e| format!(": {e}"))
            .unwrap_or_default();
        return Err(io::Error::other(format!(
            "no TLS root certificates loaded{detail}"
        )));
    }
    let config = client_config_with_roots(roots)?;
    *cached = Some(config.clone());
    Ok(config)
}

/// Verify servers against exactly the supplied roots.
pub fn client_config_with_roots(roots: RootCertStore) -> io::Result<Arc<ClientConfig>> {
    #[allow(
        deprecated,
        reason = "The workspace explicitly selects ring without aws-lc"
    )]
    let config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Accept DNS names, IPv4 and IPv6 (including bracketed URL literals).
pub fn server_name(host: &str) -> io::Result<ServerName<'static>> {
    let host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .filter(|s| s.contains(':'))
        .unwrap_or(host);
    ServerName::try_from(host.to_owned())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_server_names() {
        assert!(matches!(
            server_name("example.com"),
            Ok(ServerName::DnsName(_))
        ));
        for host in ["127.0.0.1", "[::1]", "::1"] {
            assert!(matches!(server_name(host), Ok(ServerName::IpAddress(_))));
        }
        assert_eq!(server_name("[::1]").unwrap(), server_name("::1").unwrap());
        assert!(server_name("bad host").is_err());
    }

    #[test]
    fn self_signed_root() {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(key.cert.der().clone()).unwrap();
        assert!(
            client_config_with_roots(roots)
                .unwrap()
                .alpn_protocols
                .is_empty()
        );
    }
}
