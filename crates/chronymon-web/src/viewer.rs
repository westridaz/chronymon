//! Who is looking: someone on the LAN, who sees everything, or someone
//! from the internet, who is not shown what says who uses this server
//! or how this host is laid out (clients' addresses, the LAN's busiest
//! clients, the database's path).

use std::net::IpAddr;

use chronymon_http::Request;
use chronymon_log::net::is_local;
use clap::ValueEnum;

/// Which visitors get the public view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum PublicView {
    /// Those not on the LAN: the connection's address, or, from a
    /// reverse proxy on the LAN, the client it says it forwards for.
    Auto,
    /// Everyone: for a port only an internet-facing proxy reaches.
    Always,
    /// No one.
    Never,
}

/// Whether `request` gets the public view.
///
/// A forwarding header is believed only from a peer on the LAN, the
/// reverse proxy: one straight from the internet could name any
/// address.  One that cannot be read is the internet.
pub(crate) fn is_public(request: &Request, view: PublicView) -> bool {
    match view {
        PublicView::Always => true,
        PublicView::Never => false,
        PublicView::Auto => {
            let Some(peer) = request.peer.filter(|peer| is_local(*peer)) else {
                return true;
            };
            match &request.forwarded_for {
                None => !is_local(peer),
                Some(client) => parse(client).is_none_or(|ip| !is_local(ip)),
            }
        }
    }
}

/// A forwarded client's address: bare, `[v6]:port` or `v4:port`, as
/// proxies write them.
fn parse(client: &str) -> Option<IpAddr> {
    let client = client.trim();
    if let Ok(ip) = client.parse() {
        return Some(ip);
    }
    if let Some(rest) = client.strip_prefix('[') {
        return rest.split_once(']')?.0.parse().ok();
    }
    client.rsplit_once(':')?.0.parse().ok()
}

/// An address as the public view shows it: an IPv4 address to its /16,
/// an IPv6 one to its /32, enough to say roughly where a client is and
/// not which it is.
pub(crate) fn masked(address: &str) -> String {
    match address.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            format!("{a}.{b}.x.x")
        }
        Ok(IpAddr::V6(ip)) => {
            let [a, b, ..] = ip.segments();
            format!("{a:x}:{b:x}::/32")
        }
        Err(_) => "hidden".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::PublicView;
    use super::is_public;
    use super::masked;
    use chronymon_http::Request;

    fn request(peer: &str, forwarded_for: Option<&str>) -> Request {
        Request {
            target: "/".to_owned(),
            peer: Some(peer.parse().expect("an address")),
            forwarded_for: forwarded_for.map(str::to_owned),
        }
    }

    #[test]
    fn the_lan_sees_everything_and_the_internet_the_public_view() {
        let auto = |r| is_public(&r, PublicView::Auto);
        assert!(!auto(request("192.168.1.20", None)));
        assert!(auto(request("203.0.113.7", None)));
        // From the proxy on the LAN: whoever it forwards for.
        assert!(auto(request("192.168.1.2", Some("198.51.100.4"))));
        assert!(!auto(request("192.168.1.2", Some("192.168.1.30"))));
        assert!(auto(request("192.168.1.2", Some("[2001:db8::7]:4711"))));
        assert!(!auto(request("::1", Some("10.0.0.5:5000"))));
        assert!(auto(request("192.168.1.2", Some("unknown"))));
        // Straight from the internet, a forwarding header is not believed.
        assert!(auto(request("203.0.113.7", Some("192.168.1.30"))));
        assert!(is_public(
            &request("192.168.1.20", None),
            PublicView::Always
        ));
        assert!(!is_public(&request("203.0.113.7", None), PublicView::Never));
    }

    #[test]
    fn masks_to_the_network() {
        assert_eq!(masked("203.0.113.77"), "203.0.x.x");
        assert_eq!(masked("2a02:a469:614a:5::10"), "2a02:a469::/32");
        assert_eq!(masked("ntp.example"), "hidden");
    }
}
