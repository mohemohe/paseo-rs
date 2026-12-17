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

#[cfg(test)]
mod tests {
    use super::is_loopback_host;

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
}
