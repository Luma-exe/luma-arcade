//! Which local addresses ICE may use, and TURN over TLS.
//!
//! Binding every interface (`0.0.0.0`) also binds virtual ones that can't
//! reach anything - WSL / Hyper-V switches, VPN overlays like Tailscale -
//! and every check sent from them fails ("network unreachable", "address not
//! available"). A browser only gathers on the interfaces that have a route,
//! so we do the same: the addresses the OS would send from to reach the
//! internet and to reach the server. Server-reflexive and relay candidates
//! are unaffected.

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;

/// Set to `1` to gather on every interface (the old behaviour).
pub const ALL_INTERFACES_ENV: &str = "LUMA_ICE_ALL_INTERFACES";

/// The local address the OS routes `to` through (no packet is sent).
fn route_source(to: SocketAddr) -> Option<IpAddr> {
    let bind: SocketAddr = if to.is_ipv4() { "0.0.0.0:0".parse().ok()? } else { "[::]:0".parse().ok()? };
    let socket = UdpSocket::bind(bind).ok()?;
    socket.connect(to).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    usable(ip).then_some(ip)
}

/// Addresses no remote peer could reach us on.
pub fn usable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !(v4.is_loopback() || v4.is_unspecified() || v4.is_link_local()),
        IpAddr::V6(v6) => !(v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xffc0) == 0xfe80),
    }
}

/// The IPv4 addresses to gather host candidates on: the default route's,
/// and the one towards `server_host` (when that isn't this PC).
pub fn host_addresses(server_host: Option<&str>) -> BTreeSet<IpAddr> {
    let mut out = BTreeSet::new();
    // Public addresses, only to ask the routing table; nothing is sent.
    for probe in ["8.8.8.8:53", "1.1.1.1:53"] {
        if let Some(ip) = probe.parse().ok().and_then(route_source) {
            out.insert(ip);
        }
    }
    if let Some(host) = server_host {
        if let Ok(addrs) = (host, 443).to_socket_addrs() {
            for addr in addrs.filter(|a| a.is_ipv4() && usable(a.ip())) {
                if let Some(ip) = route_source(addr) {
                    out.insert(ip);
                }
            }
        }
    }
    out
}

/// An IP filter for the setting engine, or `None` to allow everything (no
/// route found, or the user asked for every interface).
pub fn ip_filter(server_host: Option<&str>) -> Option<impl Fn(IpAddr) -> bool + Send + Sync + 'static> {
    if std::env::var(ALL_INTERFACES_ENV).is_ok_and(|v| v == "1") {
        return None;
    }
    let allowed = host_addresses(server_host);
    if allowed.is_empty() {
        return None;
    }
    log::debug!("ICE host addresses: {allowed:?}");
    Some(move |ip: IpAddr| allowed.contains(&ip))
}

/// TLS settings for `turns:` servers, trusting the system's certificate store.
pub fn turn_tls() -> Option<webrtc::peer_connection::turn_tls::TurnTlsConfig> {
    use webrtc::peer_connection::turn_tls::rustls::RootCertStore;
    use webrtc::peer_connection::turn_tls::{TurnTlsConfig, TurnTlsTrust};
    let found = rustls_native_certs::load_native_certs();
    let mut roots = RootCertStore::empty();
    let (added, _) = roots.add_parsable_certificates(found.certs);
    if added == 0 {
        log::warn!("no trusted root certificates found; turns: servers won't be used");
        return None;
    }
    match TurnTlsConfig::new(TurnTlsTrust::Roots(Arc::new(roots))) {
        Ok(tls) => Some(tls),
        Err(e) => {
            log::warn!("TURN over TLS unavailable: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unusable_addresses() {
        assert!(!usable("127.0.0.1".parse().unwrap()));
        assert!(!usable("169.254.1.2".parse().unwrap()));
        assert!(!usable("fe80::1".parse().unwrap()));
        assert!(usable("192.168.0.148".parse().unwrap()));
        assert!(usable("2001:db8::1".parse().unwrap()));
    }
}
