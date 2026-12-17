use std::{net::SocketAddr, sync::Arc};

use rustls::{RootCertStore, ServerConfig};
use rustls_pki_types::PrivatePkcs8KeyDer;
use tokio::{
    io::copy_bidirectional,
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_rustls::TlsAcceptor;

pub struct TlsProxy {
    addr: SocketAddr,
    cert: rcgen::Certificate,
    pem: String,
    listener: JoinHandle<()>,
}

#[allow(dead_code)]
impl TlsProxy {
    /// Terminate TLS on a fresh loopback port and forward to a plaintext daemon.
    pub async fn start(upstream: SocketAddr, sans: &[&str]) -> TlsProxy {
        let names = sans.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(names).unwrap();
        let key = PrivatePkcs8KeyDer::from(signing_key.serialize_der());
        #[allow(
            deprecated,
            reason = "The workspace explicitly selects ring without aws-lc"
        )]
        let config =
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert.der().clone()], key.into())
                .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let listener = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    // Rejected certificates and abrupt disconnects are expected in tests.
                    if let Ok(mut tls) = acceptor.accept(socket).await {
                        let mut plain = TcpStream::connect(upstream).await.unwrap();
                        let _ = copy_bidirectional(&mut tls, &mut plain).await;
                    }
                });
            }
        });
        Self {
            addr,
            pem: cert.pem(),
            cert,
            listener,
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn cert_pem(&self) -> &str {
        &self.pem
    }

    pub fn roots(&self) -> RootCertStore {
        let mut roots = RootCertStore::empty();
        roots.add(self.cert.der().clone()).unwrap();
        roots
    }
}

impl Drop for TlsProxy {
    fn drop(&mut self) {
        self.listener.abort();
    }
}
