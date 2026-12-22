//! Addresses, as the daemon and the view both class them.

use std::net::IpAddr;

/// Whether `ip` is on the LAN rather than the internet: private
/// (RFC 1918), shared (RFC 6598, carrier-grade NAT), link-local,
/// loopback, or IPv6 unique-local (`fc00::/7`) or link-local; an
/// IPv4-mapped IPv6 address as its IPv4 one.
#[must_use]
pub fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            ip.is_private()
                || ip.is_link_local()
                || ip.is_loopback()
                || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_local(IpAddr::V4(v4));
            }
            let first = ip.segments()[0];
            ip.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_local;

    #[test]
    fn classes_the_lan_and_the_internet() {
        for local in [
            "10.1.2.3",
            "192.168.1.9",
            "172.16.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:192.168.1.2",
        ] {
            assert!(is_local(local.parse().expect("an address")), "{local}");
        }
        for internet in [
            "8.8.8.8",
            "100.128.0.1",
            "2a02:a469:614a:5::10",
            "::ffff:8.8.8.8",
        ] {
            assert!(
                !is_local(internet.parse().expect("an address")),
                "{internet}"
            );
        }
    }
}
