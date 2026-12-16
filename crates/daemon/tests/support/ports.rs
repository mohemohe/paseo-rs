use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicU32, Ordering};

/// Probe below the default Linux and macOS ephemeral ranges so parallel port-0
/// binds cannot claim the port between dropping the probe and the daemon bind.
pub fn reserved_addr() -> SocketAddr {
    const COUNT: u32 = 20_000;
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let start = (std::process::id() % COUNT) * 97;
    loop {
        let offset = NEXT.fetch_add(1, Ordering::Relaxed);
        assert!(offset < COUNT, "exhausted daemon test ports");
        let port = 10_000 + ((start + offset) % COUNT) as u16;
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        if TcpListener::bind(addr).is_ok() {
            return addr;
        }
    }
}
