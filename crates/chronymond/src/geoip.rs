//! Clients placed by country, from a IP-to-country database in the MMDB format
//! (`DB-IP`'s free "IP to Country Lite", or `MaxMind` `GeoLite2` Country or
//! City): read whole into memory once, at start.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::Path;

use chronymon_log::writer::ClientCountry;
use maxminddb::PathElement;
use maxminddb::Reader;

/// A IP-to-country database.
pub(crate) struct GeoIp(Reader<Vec<u8>>);

impl std::fmt::Debug for GeoIp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("GeoIp")
            .field(&self.0.metadata().database_type)
            .finish()
    }
}

impl GeoIp {
    /// Read the database at `path`.
    pub(crate) fn open(path: &Path) -> Result<Self, maxminddb::MaxMindDbError> {
        Reader::open_readfile(path).map(Self)
    }

    /// The database's kind and build date, to say what was read.
    pub(crate) fn describe(&self) -> String {
        let metadata = self.0.metadata();
        let built = jiff::Timestamp::from_second(i64::try_from(metadata.build_epoch).unwrap_or(0))
            .map_or_else(|_| "?".to_owned(), |t| t.strftime("%Y-%m-%d").to_string());
        format!("{}, built {built}", metadata.database_type)
    }

    /// `ip`'s country, ISO 3166-1 alpha-2; none where the database has
    /// none.
    pub(crate) fn country(&self, ip: IpAddr) -> Option<String> {
        const PATH: [PathElement<'static>; 2] =
            [PathElement::Key("country"), PathElement::Key("iso_code")];
        let found = self.0.lookup(ip).ok()?;
        found.decode_path::<String>(&PATH).ok().flatten()
    }
}

/// Clients counted by country: each client's country by `country`,
/// and whether it is active; those with none are left out.  Most first.
pub(crate) fn by_country(
    clients: impl IntoIterator<Item = (IpAddr, bool)>,
    country: impl Fn(IpAddr) -> Option<String>,
) -> Vec<ClientCountry> {
    let mut counts: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for (ip, active) in clients {
        if let Some(code) = country(ip) {
            let entry = counts.entry(code).or_default();
            entry.0 += 1;
            entry.1 += u64::from(active);
        }
    }
    let mut countries: Vec<ClientCountry> = counts
        .into_iter()
        .map(|(country, (clients, active))| ClientCountry {
            country,
            clients,
            active,
        })
        .collect();
    countries.sort_by(|a, b| {
        b.clients
            .cmp(&a.clients)
            .then_with(|| a.country.cmp(&b.country))
    });
    countries
}

#[cfg(test)]
mod tests {
    use super::GeoIp;
    use super::by_country;
    use std::net::IpAddr;

    /// With a real database named in `CHRONYMON_TEST_GEOIP`, places a
    /// few well-known addresses; without one, passes untried.
    #[test]
    fn places_known_addresses_in_a_real_database() {
        let Ok(path) = std::env::var("CHRONYMON_TEST_GEOIP") else {
            return;
        };
        let geoip = GeoIp::open(path.as_ref()).expect("a database");
        let ip = |s: &str| s.parse::<IpAddr>().expect("an address");
        // A Dutch network, and Germany's PTB's time server.
        assert_eq!(
            geoip.country(ip("2a02:a469:614a:5::10")).as_deref(),
            Some("NL")
        );
        assert_eq!(geoip.country(ip("192.53.103.108")).as_deref(), Some("DE"));
        assert_eq!(geoip.country(ip("192.168.1.1")), None);
        assert!(!geoip.describe().is_empty());
    }

    #[test]
    fn counts_clients_by_country_most_first() {
        let ip = |s: &str| s.parse::<IpAddr>().expect("an address");
        let country = |ip: IpAddr| match ip.to_string().as_str() {
            "192.0.2.1" | "192.0.2.2" => Some("NL".to_owned()),
            "198.51.100.1" => Some("DE".to_owned()),
            _ => None,
        };
        let counted = by_country(
            [
                (ip("192.0.2.1"), true),
                (ip("192.0.2.2"), false),
                (ip("198.51.100.1"), true),
                (ip("203.0.113.1"), true),
            ],
            country,
        );
        let flat: Vec<(&str, u64, u64)> = counted
            .iter()
            .map(|c| (c.country.as_str(), c.clients, c.active))
            .collect();
        assert_eq!(flat, [("NL", 2, 1), ("DE", 1, 1)]);
    }
}
