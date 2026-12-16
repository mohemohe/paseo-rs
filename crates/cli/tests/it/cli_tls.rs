use std::fs;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

use tokio::process::Command;
use tokio::time::timeout;

use crate::binary;
use crate::daemon::{shutdown_test_daemon, start_test_daemon};

#[path = "../../../client/tests/support/tls_proxy.rs"]
mod tls_proxy;

async fn status(home: &Path, host: &str, pem: &str) -> Output {
    let roots = home.join("roots.pem");
    fs::write(&roots, pem).unwrap();
    let mut command = Command::new(binary::paseo_rs());
    command
        .env("HOME", home)
        .env("PASEO_HOME", home)
        .env_remove("PASEO_HOST")
        .env_remove("PASEO_PASSWORD")
        .env_remove("SSL_CERT_DIR")
        .env("SSL_CERT_FILE", roots)
        .args(["--json", "--host", host, "daemon", "status"])
        .kill_on_drop(true);
    timeout(Duration::from_secs(15), command.output())
        .await
        .expect("daemon status timed out")
        .unwrap()
}

#[tokio::test]
async fn wss_daemon_status_uses_ssl_cert_file() {
    let home = tempfile::tempdir().unwrap();
    let client = tempfile::tempdir().unwrap();
    let daemon = start_test_daemon(&home).await;
    let proxy = tls_proxy::TlsProxy::start(daemon.local_addr(), &["localhost"]).await;
    let host = format!("wss://localhost:{}", proxy.addr().port());
    let trusted = status(client.path(), &host, proxy.cert_pem()).await;
    let unrelated = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let untrusted = status(client.path(), &host, &unrelated.cert.pem()).await;
    shutdown_test_daemon(daemon).await;

    assert!(trusted.status.success(), "{trusted:?}");
    let data: serde_json::Value = serde_json::from_slice(&trusted.stdout).unwrap();
    assert_eq!(data["connected"].as_bool(), Some(true), "{data}");
    assert!(!untrusted.status.success(), "{untrusted:?}");
    let error = String::from_utf8_lossy(&untrusted.stderr);
    assert!(error.contains("certificate"), "{error}");
}
