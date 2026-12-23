//! chronyd's client log (`clients`), read every few minutes: how many
//! NTP clients it holds, over IPv4 and IPv6, how many asked lately, and
//! the busiest.  Read-only: chronyd's counters are never reset.

use std::cmp::Reverse;
use std::net::IpAddr;
use std::time::Duration;
use std::time::Instant;

use chronymon_control::client::Client;
use chronymon_control::error::Error;
use chronymon_control::report::Address;
use chronymon_control::report::ClientAccess;
use chronymon_log::net::is_local;
use chronymon_log::writer::Batch;
use chronymon_log::writer::ClientCountry;
use chronymon_log::writer::ClientCounts;
use chronymon_log::writer::TopClient;
use jiff::Timestamp;

use crate::geoip::GeoIp;
use crate::geoip::by_country;

/// How many of the busiest clients are kept, on the LAN and from the
/// internet each.
const TOP: usize = 25;
/// The most clients read: chronyd's default `clientloglimit` holds a
/// few thousand; a larger one is read no further.
const MOST: usize = 100_000;

/// Counts chronyd's client log when due.
#[derive(Debug)]
pub(crate) struct Clients {
    /// How often; also the window a client counts as active in.
    every: Duration,
    /// When last read; none before the first.
    read: Option<Instant>,
    /// Whether a refusal was said, so it is said once.
    refused: bool,
    /// The IP-to-country database clients are placed by, if given.
    geoip: Option<GeoIp>,
}

/// One count, read and not yet recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Count {
    counts: ClientCounts,
    top: Vec<TopClient>,
    /// The internet's clients by country, and the database that placed
    /// them; none without one.
    countries: Option<(Vec<ClientCountry>, String)>,
}

impl Clients {
    pub(crate) const fn new(every: Duration, geoip: Option<GeoIp>) -> Self {
        Self {
            every,
            read: None,
            refused: false,
            geoip,
        }
    }

    /// Read chronyd's client log, if due.  A refusal -- `noclientlog`,
    /// or over UDP -- is said once and not fatal.
    pub(crate) fn read(&mut self, client: &mut Client) -> Option<Count> {
        if self.every.is_zero() || self.read.is_some_and(|read| read.elapsed() < self.every) {
            return None;
        }
        self.read = Some(Instant::now());
        match client.all_client_accesses(MOST) {
            Ok(clients) => {
                self.refused = false;
                let window = self.every.as_secs();
                let mut counted = count(&clients, window);
                counted.countries = self
                    .geoip
                    .as_ref()
                    .map(|geoip| (countries(&clients, window, geoip), geoip.describe()));
                Some(counted)
            }
            Err(e) => {
                if !self.refused {
                    eprintln!("chronymond: clients: {e}: not counted");
                    self.refused = true;
                }
                if matches!(e, Error::Status(_)) {
                    None
                } else {
                    // A transport failure: try again next poll.
                    self.read = None;
                    None
                }
            }
        }
    }
}

impl Count {
    /// These counts, the clients placed by `countries` from `geoip`.
    pub(crate) fn placed(mut self, countries: Vec<ClientCountry>, geoip: &GeoIp) -> Self {
        self.countries = Some((countries, geoip.describe()));
        self
    }

    pub(crate) fn record(
        &self,
        batch: &Batch<'_>,
        at: Timestamp,
    ) -> chronymon_log::error::Result<()> {
        batch.clients(at, &self.counts, &self.top)?;
        match &self.countries {
            Some((countries, source)) => batch.client_countries(at, countries, source),
            None => Ok(()),
        }
    }
}

/// Whether `address` is on the LAN rather than the internet.
fn local(address: &Address) -> bool {
    matches!(address, Address::Ip(ip) if is_local(*ip))
}

/// The internet's NTP clients by country, active within `window`.
pub(crate) fn countries(
    clients: &[ClientAccess],
    window: u64,
    geoip: &GeoIp,
) -> Vec<ClientCountry> {
    let internet = clients
        .iter()
        .filter(|c| c.ntp_hits > 0)
        .filter_map(|c| match c.address {
            Address::Ip(ip) if !is_local(ip) => Some((
                ip,
                c.last_ntp_ago.is_some_and(|ago| u64::from(ago) <= window),
            )),
            _ => None,
        });
    by_country(internet, |ip| geoip.country(ip))
}

/// The client log's NTP clients counted, and the busiest `TOP` on the
/// LAN and from the internet each.
pub(crate) fn count(clients: &[ClientAccess], window: u64) -> Count {
    let ntp: Vec<&ClientAccess> = clients.iter().filter(|c| c.ntp_hits > 0).collect();
    let is = |v4: bool| {
        ntp.iter()
            .filter(|c| matches!(c.address, Address::Ip(ip) if ip.is_ipv4() == v4))
            .count() as u64
    };
    let active = ntp
        .iter()
        .filter(|c| c.last_ntp_ago.is_some_and(|ago| u64::from(ago) <= window))
        .count() as u64;
    let is_active = |c: &&&ClientAccess| c.last_ntp_ago.is_some_and(|ago| u64::from(ago) <= window);
    let on_lan: Vec<&&ClientAccess> = ntp.iter().filter(|c| local(&c.address)).collect();
    let mut busiest = ntp.clone();
    busiest.sort_by_key(|c| Reverse(c.ntp_hits));
    let lan = busiest.iter().filter(|c| local(&c.address)).take(TOP);
    let internet = busiest.iter().filter(|c| !local(&c.address)).take(TOP);
    let top = internet
        .chain(lan)
        .map(|c| TopClient {
            address: match c.address {
                Address::Ip(IpAddr::V4(ip)) => ip.to_string(),
                Address::Ip(IpAddr::V6(ip)) => ip.to_string(),
                other => format!("{other:?}"),
            },
            ntp_hits: u64::from(c.ntp_hits),
            ntp_drops: u64::from(c.ntp_drops),
            interval: c.ntp_interval.map(i64::from),
            last_ago: c.last_ntp_ago.map(u64::from),
            local: local(&c.address),
        })
        .collect();
    Count {
        counts: ClientCounts {
            clients: ntp.len() as u64,
            ipv4: is(true),
            ipv6: is(false),
            active,
            window,
            local: on_lan.len() as u64,
            local_active: on_lan.iter().filter(|c| is_active(c)).count() as u64,
        },
        top,
        countries: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(ip: IpAddr, ntp_hits: u32, last: Option<u32>) -> ClientAccess {
        ClientAccess {
            address: Address::Ip(ip),
            ntp_hits,
            ntp_drops: 0,
            ntp_interval: Some(6),
            last_ntp_ago: last,
            nts_ke_hits: 0,
            command_hits: 0,
        }
    }

    #[test]
    fn counts_ntp_clients_by_family_and_activity() {
        let v6: IpAddr = "2001:db8::1".parse().expect("an address");
        let clients = [
            client(IpAddr::from([192, 0, 2, 1]), 10, Some(30)),
            client(IpAddr::from([192, 0, 2, 2]), 500, Some(1000)),
            client(v6, 40, Some(5)),
            // chronyc, only commands: not an NTP client.
            client(IpAddr::from([127, 0, 0, 1]), 0, None),
        ];
        let got = count(&clients, 300);
        assert_eq!(
            got.counts,
            ClientCounts {
                clients: 3,
                ipv4: 2,
                ipv6: 1,
                active: 2,
                window: 300,
                local: 0,
                local_active: 0,
            }
        );
        let order: Vec<&str> = got.top.iter().map(|c| c.address.as_str()).collect();
        assert_eq!(order, ["192.0.2.2", "2001:db8::1", "192.0.2.1"]);
    }

    #[test]
    fn tells_the_lan_from_the_internet() {
        let lan = [
            "10.0.20.150",
            "192.168.1.2",
            "172.16.0.1",
            "100.64.0.9",
            "fd12::1",
            "fe80::1",
        ];
        let internet = [
            "198.51.100.7",
            "2a02:a469:614a:5::10",
            "100.128.0.1",
            "172.32.0.1",
        ];
        for a in lan {
            assert!(local(&Address::Ip(a.parse().expect(a))), "{a}");
        }
        for a in internet {
            assert!(!local(&Address::Ip(a.parse().expect(a))), "{a}");
        }
        // The internet's busiest first, then the LAN's, each by requests.
        let clients = [
            client(IpAddr::from([10, 0, 0, 2]), 900, Some(1)),
            client(IpAddr::from([198, 51, 100, 1]), 5, Some(1)),
        ];
        let got = count(&clients, 300);
        let order: Vec<(&str, bool)> = got
            .top
            .iter()
            .map(|c| (c.address.as_str(), c.local))
            .collect();
        assert_eq!(order, [("198.51.100.1", false), ("10.0.0.2", true)]);
        assert_eq!((got.counts.local, got.counts.local_active), (1, 1));
    }
}
