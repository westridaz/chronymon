//! One `CenterClick` appliance watched alone, in place of chronyd, for a
//! dashboard of its own: its `/json` every [`EVERY`] into the tables
//! chronyd's server fills, so that the GPS, Traffic and Health pages
//! show it as they show chronyd's.
//!
//! - `status`: up while the appliance answers, down, with why, when not.
//! - `appliance`: everything the status says, a row a read.
//! - `gnss`, `gnss_constellation`, `gnss_satellite`: its receiver's
//!   fix, the constellations' signal and each satellite's place in the
//!   sky, every [`SKY_EVERY`]; and where it is, in whole degrees, unless
//!   the appliance hides it.
//! - `server_stats`: the NTP requests it received, counted from its
//!   packet rate, as chronyd counts its own.
//! - `appliance_source`: its NTP sources, from its NTP Details page's
//!   peer table, every [`SKY_EVERY`].
//! - `client_counts`, `client_top`, `client_country`: its client list,
//!   `/clientsjson`, every so often: tens of megabytes on a busy server.

use std::io::Read;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context as _;
use anyhow::Result;
use chronymon_control::report::Address;
use chronymon_control::report::ClientAccess;
use chronymon_control::report::ServerStats;
use chronymon_control::report::ServerTimestamps;
use chronymon_log::writer::ApplianceSource;
use chronymon_log::writer::Batch;
use chronymon_log::writer::ChronydState;
use chronymon_log::writer::ClientCounts;
use chronymon_log::writer::Gnss;
use chronymon_log::writer::GnssConstellation;
use chronymon_log::writer::GnssSatellite;
use chronymon_log::writer::Log;
use jiff::Timestamp;
use serde::Deserialize;
use serde::de::DeserializeSeed;
use serde::de::IgnoredAny;
use serde::de::MapAccess;
use serde::de::Visitor;
use serde_json::Value;
use signal_hook::consts::SIGINT;
use signal_hook::consts::SIGTERM;
use signal_hook::iterator::Signals;

use crate::appliances::Appliance;
use crate::appliances::STATUS_PATH;
use crate::appliances::TIMEOUT;
use crate::appliances::status_of;
use crate::clients::Count;
use crate::clients::count;
use crate::clients::countries;
use crate::geoip::GeoIp;
use crate::ntpq;
use crate::retention::Retention;

/// How often the status is read.
const EVERY: Duration = Duration::from_secs(30);
/// How often the receiver's fix, signal and sky are recorded.
const SKY_EVERY: Duration = Duration::from_secs(60);
/// How often the client counts are recorded from the status, when the
/// client list is not read.
const COUNTS_EVERY: Duration = Duration::from_secs(300);
/// The path of the client list.
const CLIENTS_PATH: &str = "/clientsjson";
/// How long the client list may take to arrive.
const CLIENTS_TIMEOUT: Duration = Duration::from_secs(600);
/// The most of it read: a busy appliance's runs to tens of megabytes.
const CLIENTS_MOST: u64 = 1 << 30;
/// Seconds since its last request within which a client is active.
const ACTIVE_WINDOW: u64 = 3600;
/// The longest gap, in reads, a packet rate is counted across: after a
/// longer one, its requests are not known.
const MOST_GAP: u32 = 4;

/// What [`run`] needs of chronymond's options.
pub(crate) struct Options {
    pub(crate) database: PathBuf,
    pub(crate) geoip: Option<PathBuf>,
    /// Between reads of the client list; zero reads it never.
    pub(crate) clients_every: Duration,
    pub(crate) retention_days: u64,
    /// The addresses the NTP Pool knows the appliance by, for its
    /// scores.
    pub(crate) pool: Vec<IpAddr>,
    /// Names to show its sources by, each `(address, name)`.
    pub(crate) source_names: Vec<(String, String)>,
}

/// Watch `appliance` until a signal.
pub(crate) fn run(appliance: &Appliance, options: &Options) -> Result<()> {
    let mut log = Log::open(&options.database)
        .with_context(|| format!("opening {}", options.database.display()))?;
    eprintln!(
        "chronymond: version {}, watching the appliance {} at {} every {EVERY:?}, in place of chronyd",
        env!("CARGO_PKG_VERSION"),
        appliance.name,
        appliance.url
    );
    let geoip = match &options.geoip {
        Some(path) => {
            let geoip = GeoIp::open(path).with_context(|| format!("reading {}", path.display()))?;
            eprintln!(
                "chronymond: placing clients by {} ({})",
                path.display(),
                geoip.describe()
            );
            Some(geoip)
        }
        None => None,
    };
    let clients = if options.clients_every.is_zero() {
        None
    } else {
        eprintln!(
            "chronymond: reading {}'s client list every {:?}",
            appliance.name, options.clients_every
        );
        Some(start_clients(
            appliance.url.clone(),
            options.clients_every,
            geoip,
        )?)
    };
    let pool = crate::start_pool(&options.pool)?;
    let (stop, stopped) = mpsc::channel();
    let mut signals = Signals::new([SIGTERM, SIGINT]).context("watching for signals")?;
    thread::Builder::new()
        .name("chronymond-signals".to_owned())
        .spawn(move || {
            for signal in signals.forever() {
                eprintln!("chronymond: signal {signal}, stopping");
                if stop.send(()).is_err() {
                    break;
                }
            }
        })
        .context("starting the signal thread")?;
    log.write(|batch| {
        batch.watched_appliance(&appliance.name)?;
        batch.source_names(&options.source_names)?;
        if !options.pool.is_empty() {
            batch.pool_addresses(&crate::pool_names(&options.pool))?;
        }
        batch.poll_interval(Timestamp::now(), EVERY.as_secs_f64())
    })?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .user_agent(concat!("chronymon/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let mut watch = Watch::new(
        appliance.name.clone(),
        options.retention_days,
        clients.is_none(),
    );
    let url = format!("{}{STATUS_PATH}", appliance.url);
    let sources_url = format!("{}{}", appliance.url, ntpq::PATH);
    let mut next = Instant::now();
    loop {
        let read = get(&agent, &url);
        let sources = watch
            .sources_due()
            .then(|| get_text(&agent, &sources_url).map(|page| ntpq::sources(&page)));
        let counted = clients.as_ref().and_then(|c| c.try_iter().last());
        log.write(|batch| {
            let at = Timestamp::now();
            watch.record(batch, at, read)?;
            if let Some(sources) = sources {
                watch.record_sources(batch, at, sources)?;
            }
            if let Some(count) = &counted {
                count.record(batch, at)?;
            }
            if let Some(pool) = &pool {
                pool.poll(batch)?;
            }
            Ok::<_, chronymon_log::error::Error>(())
        })?;
        next += EVERY;
        let now = Instant::now();
        if next < now {
            next = now;
        }
        match stopped.recv_timeout(next - now) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    eprintln!("chronymond: stopped");
    Ok(())
}

/// The appliance's status, read, or why not.
fn get(agent: &ureq::Agent, url: &str) -> Result<Value, String> {
    let body = get_text(agent, url)?;
    serde_json::from_str(&body).map_err(|e| format!("{url}: not JSON: {e}"))
}

/// A page of the appliance's, or why not.
fn get_text(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    agent
        .get(url)
        .call()
        .map_err(|e| format!("{url}: {e}"))?
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("{url}: {e}"))
}

/// What is kept from read to read.
struct Watch {
    name: String,
    retention: Retention,
    /// Whether the client counts come from the status, the list not
    /// being read.
    counts_from_status: bool,
    /// Whether the last read failed, so a failure is said once.
    failing: bool,
    /// When the receiver's fix, signal and sky were last recorded.
    sky_at: Option<Instant>,
    /// When the counts were last recorded from the status.
    counts_at: Option<Instant>,
    /// When the sources were last read, and whether that read failed,
    /// so a failure is said once.
    sources_at: Option<Instant>,
    sources_failing: bool,
    /// Whether the receiver's place is recorded.
    placed: bool,
    /// NTP requests received and responses sent, counted from the
    /// packet rates since the start, and when last counted.
    received: f64,
    sent: f64,
    counted_at: Option<Instant>,
}

impl Watch {
    fn new(name: String, retention_days: u64, counts_from_status: bool) -> Self {
        Self {
            name,
            retention: Retention::new(retention_days),
            counts_from_status,
            failing: false,
            sky_at: None,
            counts_at: None,
            sources_at: None,
            sources_failing: false,
            placed: false,
            received: 0.0,
            sent: 0.0,
            counted_at: None,
        }
    }

    fn record(
        &mut self,
        batch: &Batch<'_>,
        at: Timestamp,
        read: Result<Value, String>,
    ) -> chronymon_log::error::Result<()> {
        let parsed =
            read.and_then(|json| status_of(&self.name, &json).map(|status| (json, status)));
        match parsed {
            Ok((json, status)) => {
                if self.failing {
                    eprintln!("chronymond: appliance {}: read again", self.name);
                    self.failing = false;
                }
                batch.status(at, ChronydState::Up, None, None)?;
                batch.appliance(at, &status)?;
                self.count_requests(batch, at, status.rx_rate, status.tx_rate)?;
                if self.sky_at.is_none_or(|sky| sky.elapsed() >= SKY_EVERY) {
                    self.sky(batch, at, &json)?;
                    self.sky_at = Some(Instant::now());
                }
                if self.counts_from_status
                    && self
                        .counts_at
                        .is_none_or(|counts| counts.elapsed() >= COUNTS_EVERY)
                {
                    if let Some(counts) = counts_of(&json) {
                        batch.clients(at, &counts, &[])?;
                    }
                    self.counts_at = Some(Instant::now());
                }
            }
            Err(e) => {
                if !self.failing {
                    eprintln!("chronymond: appliance {}: {e}", self.name);
                    self.failing = true;
                }
                self.counted_at = None;
                batch.status(at, ChronydState::Down, Some(&e), None)?;
                batch.appliance(
                    at,
                    &chronymon_log::writer::ApplianceStatus {
                        name: self.name.clone(),
                        error: Some(e),
                        ..Default::default()
                    },
                )?;
            }
        }
        self.retention.poll(batch, at)
    }

    /// Whether the sources are due a read.
    fn sources_due(&mut self) -> bool {
        let due = self.sources_at.is_none_or(|at| at.elapsed() >= SKY_EVERY);
        if due {
            self.sources_at = Some(Instant::now());
        }
        due
    }

    /// The sources read, if the page had them.
    fn record_sources(
        &mut self,
        batch: &Batch<'_>,
        at: Timestamp,
        read: Result<Vec<ApplianceSource>, String>,
    ) -> chronymon_log::error::Result<()> {
        let read = read.and_then(|sources| {
            if sources.is_empty() {
                Err(format!("no peer table on its {} page", ntpq::PATH))
            } else {
                Ok(sources)
            }
        });
        match read {
            Ok(sources) => {
                if self.sources_failing {
                    eprintln!("chronymond: appliance {}: sources read again", self.name);
                    self.sources_failing = false;
                }
                batch.appliance_sources(at, &self.name, &sources)
            }
            Err(e) => {
                if !self.sources_failing {
                    eprintln!("chronymond: appliance {}: sources: {e}", self.name);
                    self.sources_failing = true;
                }
                Ok(())
            }
        }
    }

    /// The requests received and responses sent since the last read,
    /// from the packet rates, as chronyd's counters: counters reset by a
    /// restart, as chronyd's are by its own.  The responses are counted
    /// as timestamped by the daemon: the appliance does not say where.
    fn count_requests(
        &mut self,
        batch: &Batch<'_>,
        at: Timestamp,
        received: Option<f64>,
        sent: Option<f64>,
    ) -> chronymon_log::error::Result<()> {
        let now = Instant::now();
        let Some(received) = received.filter(|r| *r >= 0.0) else {
            self.counted_at = None;
            return Ok(());
        };
        let sent = sent.filter(|r| *r >= 0.0).unwrap_or(received);
        if let Some(then) = self.counted_at {
            let gap = now - then;
            if gap <= EVERY * MOST_GAP {
                self.received += received * gap.as_secs_f64();
                self.sent += sent * gap.as_secs_f64();
            }
        }
        self.counted_at = Some(now);
        batch.server_stats(
            at,
            &ServerStats {
                ntp_received: self.received as u64,
                ntp_dropped: 0,
                command_received: 0,
                command_dropped: 0,
                log_dropped: 0,
                nts_ke_accepted: 0,
                nts_ke_dropped: 0,
                ntp_authenticated: 0,
                ntp_interleaved: 0,
                timestamps: Some(ServerTimestamps {
                    daemon_transmit: self.sent as u64,
                    ..ServerTimestamps::default()
                }),
            },
        )
    }

    /// The receiver's fix, each constellation's signal and each
    /// satellite, as gpsd's are recorded, under the appliance's name.
    fn sky(
        &mut self,
        batch: &Batch<'_>,
        at: Timestamp,
        json: &Value,
    ) -> chronymon_log::error::Result<()> {
        let Some(gps) = json.get("gps") else {
            return Ok(());
        };
        let whole = |key: &str| gps.get(key).and_then(Value::as_i64);
        batch.gnss(
            at,
            &self.name,
            &Gnss {
                mode: mode_of(gps.get("mode").and_then(Value::as_str)),
                status: None,
                satellites_used: whole("sat_used"),
                satellites_seen: whole("sat_seen"),
                gdop: None,
                pdop: None,
                hdop: None,
                vdop: None,
                tdop: None,
            },
        )?;
        let satellites = satellites_of(gps);
        if !satellites.is_empty() {
            batch.gnss_constellations(at, &self.name, &constellations_of(&satellites))?;
            batch.gnss_satellites(at, &self.name, &satellites)?;
        }
        let hidden = json
            .get("HIDELOC")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !self.placed && !hidden {
            let degrees = |key: &str| {
                gps.get(key)
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
            };
            if let (Some(lat), Some(lon)) = (degrees("lat_raw"), degrees("lon_raw"))
                && (lat, lon) != (0.0, 0.0)
            {
                batch.receiver_place(&self.name, lat.round() as i64, lon.round() as i64)?;
                self.placed = true;
            }
        }
        Ok(())
    }
}

/// gpsd's fix mode, from the appliance's: 3 a 3D fix, 2 a 2D, 1 none.
fn mode_of(mode: Option<&str>) -> i64 {
    match mode.map(str::to_ascii_lowercase).as_deref() {
        Some("3d-fix") => 3,
        Some("2d-fix") => 2,
        Some("no-fix") => 1,
        _ => 0,
    }
}

/// `gps.sat_list`, by constellation then PRN, as satellites.  A place
/// hidden ("private") is none.
fn satellites_of(gps: &Value) -> Vec<GnssSatellite> {
    let Some(list) = gps.get("sat_list").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut satellites = Vec::new();
    for (constellation, by_prn) in list {
        let Some(by_prn) = by_prn.as_object() else {
            continue;
        };
        for (prn, satellite) in by_prn {
            let number = |key: &str| {
                satellite
                    .get(key)
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
            };
            let Some(svid) = satellite
                .get("prn")
                .and_then(Value::as_i64)
                .or_else(|| prn.parse().ok())
            else {
                continue;
            };
            satellites.push(GnssSatellite {
                constellation: constellation.clone(),
                svid,
                azimuth: number("azim"),
                elevation: number("elev"),
                // No signal is none, as gpsd leaves it out.
                snr: number("snr").filter(|snr| *snr > 0.0),
                used: satellite
                    .get("used")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
        }
    }
    satellites
}

/// Each constellation's satellites seen and used, and their mean signal.
fn constellations_of(satellites: &[GnssSatellite]) -> Vec<GnssConstellation> {
    let mut names: Vec<&str> = satellites
        .iter()
        .map(|s| s.constellation.as_str())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
        .into_iter()
        .map(|name| {
            let of: Vec<&GnssSatellite> = satellites
                .iter()
                .filter(|s| s.constellation == name)
                .collect();
            let mean = |used_only: bool| {
                let snrs: Vec<f64> = of
                    .iter()
                    .filter(|s| !used_only || s.used)
                    .filter_map(|s| s.snr)
                    .collect();
                (!snrs.is_empty()).then(|| snrs.iter().sum::<f64>() / snrs.len() as f64)
            };
            GnssConstellation {
                name: name.to_owned(),
                seen: of.len() as u64,
                used: of.iter().filter(|s| s.used).count() as u64,
                snr_mean: mean(false),
                snr_used_mean: mean(true),
            }
        })
        .collect()
}

/// The client counts the status gives: tracked, by family.  Activity and
/// the LAN are the client list's to tell.
fn counts_of(json: &Value) -> Option<ClientCounts> {
    let client = json.get("ntp")?.get("client")?;
    let whole = |key: &str| client.get(key).and_then(Value::as_u64);
    let clients = whole("count2").or_else(|| whole("count"))?;
    Some(ClientCounts {
        clients,
        ipv4: whole("v4_count").unwrap_or(0),
        ipv6: whole("v6_count").unwrap_or(0),
        active: clients,
        window: whole("ageout_time").unwrap_or(0),
        local: 0,
        local_active: 0,
    })
}

/// Read the client list every `every` on a thread of its own: it can
/// take minutes to arrive.
fn start_clients(
    url: String,
    every: Duration,
    geoip: Option<GeoIp>,
) -> Result<mpsc::Receiver<Count>> {
    let (send, receive) = mpsc::channel();
    thread::Builder::new()
        .name("chronymond-clients".to_owned())
        .spawn(move || {
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .timeout_global(Some(CLIENTS_TIMEOUT))
                .user_agent(concat!("chronymon/", env!("CARGO_PKG_VERSION")))
                .build()
                .into();
            let url = format!("{url}{CLIENTS_PATH}");
            let mut failing = false;
            loop {
                let started = Instant::now();
                match read_clients(&agent, &url) {
                    Ok(clients) => {
                        if failing {
                            eprintln!("chronymond: clients: read again");
                            failing = false;
                        }
                        let mut counted = count(&clients, ACTIVE_WINDOW);
                        if let Some(geoip) = &geoip {
                            counted =
                                counted.placed(countries(&clients, ACTIVE_WINDOW, geoip), geoip);
                        }
                        if send.send(counted).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        if !failing {
                            eprintln!("chronymond: clients: {e}");
                            failing = true;
                        }
                    }
                }
                thread::sleep(every.saturating_sub(started.elapsed()));
            }
        })
        .context("starting the clients thread")?;
    Ok(receive)
}

/// The client list, read as it arrives: never all of it in memory as
/// text.
fn read_clients(agent: &ureq::Agent, url: &str) -> Result<Vec<ClientAccess>, String> {
    let mut response = agent.get(url).call().map_err(|e| format!("{url}: {e}"))?;
    let reader = response
        .body_mut()
        .with_config()
        .limit(CLIENTS_MOST)
        .reader();
    parse_clients(reader).map_err(|e| format!("{url}: {e}"))
}

/// A client list, `{address: {"rx count", "tx count", "last": {"ago
/// sec"}}, ...}`, as chronyd's client log has its clients.
fn parse_clients(reader: impl Read) -> Result<Vec<ClientAccess>, serde_json::Error> {
    let mut deserializer = serde_json::Deserializer::from_reader(std::io::BufReader::new(reader));
    let clients = ClientList.deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(clients)
}

/// One client in the list: what of it is kept.
#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "rx count")]
    rx: Option<u64>,
    last: Option<Last>,
}

#[derive(Deserialize)]
struct Last {
    #[serde(rename = "ago sec")]
    ago: Option<u64>,
}

/// The list, each client made a [`ClientAccess`] as it is read.
struct ClientList;

impl<'de> DeserializeSeed<'de> for ClientList {
    type Value = Vec<ClientAccess>;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for ClientList {
    type Value = Vec<ClientAccess>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a map of client addresses")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut clients = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            let Ok(ip) = key.parse::<IpAddr>() else {
                map.next_value::<IgnoredAny>()?;
                continue;
            };
            let entry: Entry = map.next_value()?;
            let clamp = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
            clients.push(ClientAccess {
                address: Address::Ip(ip),
                ntp_hits: entry.rx.map_or(0, clamp),
                ntp_drops: 0,
                ntp_interval: None,
                last_ntp_ago: entry.last.and_then(|l| l.ago).map(clamp),
                nts_ke_hits: 0,
                command_hits: 0,
            });
        }
        Ok(clients)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = r#"{"SKU":"NTP390","HIDELOC":false,
        "gps":{"mode":"3d-fix","sat_seen":4,"sat_used":2,"lat_raw":52.4867794,"lon_raw":4.9642233,
            "sat_list":{"GPS":{"2":{"azim":243,"elev":10,"prn":2,"snr":0,"used":false},
                               "5":{"azim":40,"elev":60,"prn":5,"snr":41,"used":true}},
                        "Galileo":{"7":{"azim":120,"elev":30,"prn":7,"snr":33,"used":true},
                                   "9":{"azim":"private","elev":"private","prn":9,"snr":25,"used":false}}}},
        "ntp":{"stratum":1,"rxpkt":600.0,"client":{"count":250000,"count2":255530,"v4_count":250000,
            "v6_count":5530,"ageout_time":1320}}}"#;

    #[test]
    fn reads_the_sky_by_constellation_and_prn() {
        let json: Value = serde_json::from_str(STATUS).expect("JSON");
        let gps = json.get("gps").expect("gps");
        let satellites = satellites_of(gps);
        assert_eq!(satellites.len(), 4);
        let five = satellites.iter().find(|s| s.svid == 5).expect("PRN 5");
        assert_eq!(
            (five.constellation.as_str(), five.used, five.snr),
            ("GPS", true, Some(41.0))
        );
        let two = satellites.iter().find(|s| s.svid == 2).expect("PRN 2");
        assert_eq!(two.snr, None);
        let nine = satellites.iter().find(|s| s.svid == 9).expect("PRN 9");
        assert_eq!((nine.azimuth, nine.elevation), (None, None));
        let by = constellations_of(&satellites);
        let galileo = by.iter().find(|c| c.name == "Galileo").expect("Galileo");
        assert_eq!((galileo.seen, galileo.used), (2, 1));
        assert_eq!(galileo.snr_mean, Some(29.0));
        assert_eq!(galileo.snr_used_mean, Some(33.0));
        assert_eq!(mode_of(Some("3d-fix")), 3);
        assert_eq!(mode_of(Some("no-fix")), 1);
        assert_eq!(mode_of(None), 0);
    }

    #[test]
    fn counts_clients_from_the_status() {
        let json: Value = serde_json::from_str(STATUS).expect("JSON");
        let counts = counts_of(&json).expect("counts");
        assert_eq!(
            (counts.clients, counts.ipv4, counts.ipv6, counts.window),
            (255_530, 250_000, 5530, 1320)
        );
    }

    #[test]
    fn reads_a_client_list_as_it_arrives() {
        let list = r#"{"143.105.209.68":{"first":{"ago sec":9000,"ago desc":"2h","utc":1,"when":"x"},
                "last":{"ago sec":12,"ago desc":"12s","utc":2,"when":"y"},"rx freq":null,
                "rx count":40,"tx count":40,"rx flags":"","tx flags":"","alert":null},
            "2001:db8::20":{"last":{"ago sec":7200},"rx count":3,"tx count":3},
            "not an address":{"rx count":1}}"#;
        let clients = parse_clients(list.as_bytes()).expect("parsed");
        assert_eq!(clients.len(), 2);
        assert_eq!(
            (clients[0].ntp_hits, clients[0].last_ntp_ago),
            (40, Some(12))
        );
        assert!(matches!(clients[1].address, Address::Ip(IpAddr::V6(_))));
        let counted = count(&clients, ACTIVE_WINDOW);
        let _ = counted;
    }

    #[test]
    fn counts_requests_from_the_packet_rate_across_short_gaps_only() {
        let mut log = Log::in_memory().expect("a database");
        let mut watch = Watch::new("ntp1".to_owned(), 0, true);
        let at = Timestamp::from_second(1_800_000_000).expect("a time");
        log.write(|batch| watch.count_requests(batch, at, Some(10.0), Some(9.0)))
            .expect("written");
        assert_eq!(watch.received, 0.0);
        watch.counted_at = Some(Instant::now() - Duration::from_secs(30));
        log.write(|batch| watch.count_requests(batch, at, Some(10.0), Some(9.0)))
            .expect("written");
        assert!((watch.received - 300.0).abs() < 1.0);
        assert!((watch.sent - 270.0).abs() < 1.0);
        watch.counted_at = Some(Instant::now() - EVERY * (MOST_GAP + 1));
        log.write(|batch| watch.count_requests(batch, at, Some(10.0), Some(9.0)))
            .expect("written");
        assert!((watch.received - 300.0).abs() < 1.0);
    }
}
