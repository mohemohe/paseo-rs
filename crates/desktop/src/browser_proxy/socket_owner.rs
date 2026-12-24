//! OS-level ownership check for accepted local SOCKS5 connections.
//!
//! Mirrors upstream `socket-owner.ts`: only connections created by the current OS user are
//! admitted. Every failure (lookup error, timeout, unknown owner, missing current UID) is
//! fail-closed.

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::time::Duration;

#[cfg(any(target_os = "macos", target_os = "linux"))]
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(any(target_os = "linux", test))]
const LINUX_LOOPBACK_IPV4_HEX: &str = "0100007F";
#[cfg(any(target_os = "linux", test))]
const LINUX_LOOPBACK_IPV4_MAPPED_IPV6_HEX: &str = "0000000000000000FFFF00000100007F";

#[cfg(any(target_os = "linux", test))]
fn format_hex_port(port: u16) -> String {
    format!("{port:04X}")
}

/// Finds the UID owning the client-side loopback socket (`clientPort -> serverPort`) in the
/// contents of `/proc/net/tcp` or `/proc/net/tcp6`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn find_linux_loopback_socket_uid(
    proc_net_tcp_content: &str,
    client_port: u16,
    server_port: u16,
) -> Option<u32> {
    if client_port == 0 || server_port == 0 {
        return None;
    }
    let client_hex_port = format_hex_port(client_port);
    let server_hex_port = format_hex_port(server_port);
    let target_local_v4 = format!("{LINUX_LOOPBACK_IPV4_HEX}:{client_hex_port}");
    let target_remote_v4 = format!("{LINUX_LOOPBACK_IPV4_HEX}:{server_hex_port}");
    let target_local_v6 = format!("{LINUX_LOOPBACK_IPV4_MAPPED_IPV6_HEX}:{client_hex_port}");
    let target_remote_v6 = format!("{LINUX_LOOPBACK_IPV4_MAPPED_IPV6_HEX}:{server_hex_port}");

    for line in proc_net_tcp_content.lines().skip(1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let fields: Vec<&str> = trimmed.split_whitespace().collect();
        if fields.len() < 8 {
            continue;
        }
        let local_addr = fields[1].to_ascii_uppercase();
        let remote_addr = fields[2].to_ascii_uppercase();
        if (local_addr == target_local_v4 && remote_addr == target_remote_v4)
            || (local_addr == target_local_v6 && remote_addr == target_remote_v6)
        {
            return fields[7].parse::<u32>().ok();
        }
    }
    None
}

/// Finds the UID owning the client-side loopback socket (`clientPort -> serverPort`) in
/// machine-readable `lsof -F pun` output.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn find_darwin_loopback_socket_uid(
    lsof_output: &str,
    client_port: u16,
    server_port: u16,
) -> Option<u32> {
    if client_port == 0 || server_port == 0 {
        return None;
    }
    let expected_name = format!("127.0.0.1:{client_port}->127.0.0.1:{server_port}");
    let mut current_uid: Option<u32> = None;
    for raw_line in lsof_output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut chars = line.chars();
        let prefix = chars.next();
        let value = chars.as_str();
        match prefix {
            Some('p') => current_uid = None,
            Some('u') => current_uid = value.parse::<u32>().ok(),
            Some('n') if value == expected_name => return current_uid,
            _ => {}
        }
    }
    None
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
static CURRENT_UID: tokio::sync::OnceCell<u32> = tokio::sync::OnceCell::const_new();

#[cfg(any(target_os = "macos", target_os = "linux", test))]
async fn cached_uid<F, Fut>(
    cell: &tokio::sync::OnceCell<u32>,
    fetch: F,
    timeout: std::time::Duration,
) -> Option<u32>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<u32>>,
{
    tokio::time::timeout(
        timeout,
        cell.get_or_try_init(|| async move { fetch().await.ok_or(()) }),
    )
    .await
    .ok()?
    .ok()
    .copied()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn current_uid() -> Option<u32> {
    cached_uid(
        &CURRENT_UID,
        || async {
            let output = tokio::time::timeout(
                LOOKUP_TIMEOUT,
                tokio::process::Command::new("id")
                    .arg("-u")
                    .kill_on_drop(true)
                    .output(),
            )
            .await;
            match output {
                Ok(Ok(output)) if output.status.success() => {
                    String::from_utf8_lossy(&output.stdout)
                        .trim()
                        .parse::<u32>()
                        .ok()
                }
                _ => None,
            }
        },
        LOOKUP_TIMEOUT,
    )
    .await
}

#[cfg(target_os = "macos")]
async fn verify_platform(client_port: u16, server_port: u16) -> bool {
    let Some(expected_uid) = current_uid().await else {
        return false;
    };
    let filter = format!("-iTCP@127.0.0.1:{client_port}");
    let output = tokio::time::timeout(
        LOOKUP_TIMEOUT,
        tokio::process::Command::new("/usr/sbin/lsof")
            .args(["-nP", "-F", "pun", filter.as_str()])
            .kill_on_drop(true)
            .output(),
    )
    .await;
    let Ok(Ok(output)) = output else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    find_darwin_loopback_socket_uid(&stdout, client_port, server_port) == Some(expected_uid)
}

#[cfg(target_os = "linux")]
async fn verify_platform(client_port: u16, server_port: u16) -> bool {
    let Some(expected_uid) = current_uid().await else {
        return false;
    };
    let tcp_content = match tokio::fs::read_to_string("/proc/net/tcp").await {
        Ok(content) => content,
        Err(_) => return false,
    };
    if let Some(uid) = find_linux_loopback_socket_uid(&tcp_content, client_port, server_port) {
        return uid == expected_uid;
    }
    let tcp6_content = tokio::fs::read_to_string("/proc/net/tcp6")
        .await
        .unwrap_or_default();
    find_linux_loopback_socket_uid(&tcp6_content, client_port, server_port) == Some(expected_uid)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
async fn verify_platform(_client_port: u16, _server_port: u16) -> bool {
    false
}

/// Tells whose the connections to one proxy are.
#[derive(Default)]
pub(crate) struct SocketOwners {
    #[cfg(windows)]
    worker: super::owner_worker::OwnerWorker,
}

impl SocketOwners {
    /// Returns whether the accepted connection from `client_port` to `server_port` belongs to the
    /// current OS user. Fails closed on any lookup error.
    pub(crate) async fn verify(&self, client_port: u16, server_port: u16) -> bool {
        if client_port == 0 || server_port == 0 {
            return false;
        }
        #[cfg(windows)]
        return self.worker.owns(client_port, server_port).await;
        #[cfg(not(windows))]
        verify_platform(client_port, server_port).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_proxy_socket_owner_tests_parses_linux_proc_net_tcp_for_client_uid() {
        // 127.0.0.1 in little-endian hex is 0100007F.
        // clientPort = 45678 = 0xB26E, serverPort = 1080 = 0x0438
        let sample = [
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode",
            "   0: 0100007F:0438 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 12345 1 0000000000000000 100 0 0 10 0",
            "   1: 0100007F:B26E 0100007F:0438 01 00000000:00000000 00:00000000 00000000  1001        0 12346 1 0000000000000000 20 4 30 10 -1",
            "   2: 0100007F:0438 0100007F:B26E 01 00000000:00000000 00:00000000 00000000  1000        0 12347 1 0000000000000000 20 4 30 10 -1",
        ]
        .join("\n");

        assert_eq!(
            find_linux_loopback_socket_uid(&sample, 45678, 1080),
            Some(1001)
        );
        assert_eq!(find_linux_loopback_socket_uid(&sample, 45679, 1080), None);
    }

    #[test]
    fn browser_proxy_socket_owner_tests_parses_linux_ipv4_mapped_ipv6_entries() {
        let sample = [
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode",
            "   1: 0000000000000000FFFF00000100007F:C350 0000000000000000FFFF00000100007F:1F90 01 00000000:00000000 00:00000000 00000000  1000        0 12346",
        ]
        .join("\n");

        assert_eq!(
            find_linux_loopback_socket_uid(&sample, 50000, 8080),
            Some(1000)
        );
        assert_eq!(find_linux_loopback_socket_uid(&sample, 50001, 8080), None);
    }

    #[test]
    fn browser_proxy_socket_owner_tests_parses_darwin_lsof_output_for_client_uid() {
        let sample = ["p1234", "u501", "f12", "n127.0.0.1:45678->127.0.0.1:1080"].join("\n");
        assert_eq!(
            find_darwin_loopback_socket_uid(&sample, 45678, 1080),
            Some(501)
        );
        assert_eq!(find_darwin_loopback_socket_uid(&sample, 45679, 1080), None);
    }

    #[tokio::test]
    async fn browser_proxy_socket_owner_tests_caches_only_successful_uid() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cell = tokio::sync::OnceCell::const_new();
        let attempts = AtomicUsize::new(0);
        let lookup = || async {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            (attempt > 0).then_some(501)
        };

        let timeout = std::time::Duration::from_secs(3);

        assert_eq!(cached_uid(&cell, lookup, timeout).await, None);
        assert_eq!(cached_uid(&cell, lookup, timeout).await, Some(501));
        assert_eq!(cached_uid(&cell, lookup, timeout).await, Some(501));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn browser_proxy_socket_owner_tests_bounds_concurrent_waits_by_timeout() {
        // A fetch that fails after a long fixed delay instead of never resolving: if the outer
        // timeout in `cached_uid` regresses, the test fails deterministically instead of hanging.
        // Five waits serialized by a missing bound each take the full timeout (5 * 200ms = 1s),
        // and without the bound the delayed fetches alone take at least 1s, so 800ms separates
        // both regressions from the ~200ms a correct implementation takes.
        let cell = tokio::sync::OnceCell::const_new();
        let timeout = std::time::Duration::from_millis(200);
        let fetch = || async {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            None::<u32>
        };
        let started = std::time::Instant::now();

        let results = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(
                cached_uid(&cell, fetch, timeout),
                cached_uid(&cell, fetch, timeout),
                cached_uid(&cell, fetch, timeout),
                cached_uid(&cell, fetch, timeout),
                cached_uid(&cell, fetch, timeout),
            )
        })
        .await
        .expect("concurrent waits did not finish within 10s");
        let elapsed = started.elapsed();

        assert_eq!(results, (None, None, None, None, None));
        assert!(
            elapsed < std::time::Duration::from_millis(800),
            "elapsed: {elapsed:?}"
        );
    }

    #[test]
    fn browser_proxy_socket_owner_tests_rejects_invalid_ports() {
        let sample = ["p1234", "u501", "n127.0.0.0:0->127.0.0.1:0"].join("\n");
        assert_eq!(find_darwin_loopback_socket_uid(&sample, 0, 1080), None);
        assert_eq!(find_darwin_loopback_socket_uid(&sample, 45678, 0), None);
        assert_eq!(find_linux_loopback_socket_uid("", 0, 0), None);
    }
}
