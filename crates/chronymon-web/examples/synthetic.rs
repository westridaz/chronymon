//! Fill a database with made-up but plausible readings, through the
//! daemon's own writer, so the web view can be looked at without a
//! chronyd: a clock disciplined by a PPS refclock and six NTP servers,
//! one with a long name, as many sources as a kiosk must hold, its
//! frequency following the day's temperature, with an outage, a
//! restart, a step and a time unsynchronized, then on the local
//! reference, along the way, a seventh server removed, and a
//! `noselect` NMEA refclock whose samples stop,
//! the PPS locked to it (`refclock ... lock NMEA`), as the daemon
//! records chronyd's configuration; a gpsd receiver losing its fix, and
//! a PPS on a PTP clock's pin flapping and lost for a while; and
//! chronyd's logs as
//! the daemon reads them: refclock and tempcomp samples throughout,
//! and tracking for some hours before the daemon started, for the
//! charts to fill from.  Later, chronyd restarted with tracking.log on and a 64 s
//! update interval, a row only every few buckets, the daemon stopped
//! for a while and then recording beside the log: the log fills the
//! charts only while the daemon was stopped.
//!
//!     cargo run -p chronymon-web --example synthetic -- DATABASE [HOURS [HOST]]
//!
//! The readings end now, so the live page shows them as current.  HOST
//! says how they end, as a kind of host the pages must read right:
//! `pps` (the default) synchronized to its PPS; `ntp`, its refclocks
//! gone and its selected server, the long-named one, missing its last
//! 4 polls of 512 s, half an hour since an update, which is not
//! coasting; `gpsd-stopped`, gpsd down and the PPS locked to its NMEA
//! without samples, chronyd keeping it selected, coasting; `backups`,
//! just started, an NTP server selected before the PPS; `appliance`,
//! no chronyd at all but a `CenterClick` NTP390 watched alone, as
//! `CHRONYMOND_WATCH` has chronymond do, unreachable for a while.

use std::env;
use std::error::Error;
use std::f64::consts::TAU;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use chronymon::event::EventKind;
use chronymon::units::Ppm;
use chronymon::units::Seconds;
use chronymon_control::report::Address;
use chronymon_control::report::Leap;
use chronymon_control::report::NtpData;
use chronymon_control::report::ReferenceId;
use chronymon_control::report::SelectData;
use chronymon_control::report::SelectOptions;
use chronymon_control::report::ServerStats;
use chronymon_control::report::ServerTimestamps;
use chronymon_control::report::SourceData;
use chronymon_control::report::SourceMode;
use chronymon_control::report::SourceState;
use chronymon_control::report::SourceStats;
use chronymon_control::report::Tracking;
use chronymon_log::chrony_log::Line;
use chronymon_log::chrony_log::RefclockLine;
use chronymon_log::chrony_log::TempcompLine;
use chronymon_log::chrony_log::TrackingLine;
use chronymon_log::schema::RefclockLock;
use chronymon_log::schema::Tempcomp;
use chronymon_log::schema::Trouble;
use chronymon_log::writer::ApplianceSource;
use chronymon_log::writer::ApplianceStatus;
use chronymon_log::writer::Batch;
use chronymon_log::writer::ChronydState;
use chronymon_log::writer::ClientCountry;
use chronymon_log::writer::ClientCounts;
use chronymon_log::writer::Gnss;
use chronymon_log::writer::GnssConstellation;
use chronymon_log::writer::GnssSatellite;
use chronymon_log::writer::HostHealth;
use chronymon_log::writer::Log;
use chronymon_log::writer::PoolMonitor;
use chronymon_log::writer::PoolScore;
use chronymon_log::writer::TopClient;
use jiff::Timestamp;

/// How the readings end: the kind of host, at the end of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Host {
    Pps,
    Ntp,
    GpsdStopped,
    Backups,
    Appliance,
}

impl Host {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "pps" => Some(Self::Pps),
            "ntp" => Some(Self::Ntp),
            "gpsd-stopped" => Some(Self::GpsdStopped),
            "backups" => Some(Self::Backups),
            "appliance" => Some(Self::Appliance),
            _ => None,
        }
    }
}

/// The `ntp` host's poll of its selected server, in seconds, and its
/// reachability, the last 4 polls lost.
const NTP_HOST_POLL: i64 = 512;
const NTP_HOST_REACH: u16 = 0o360;
/// Seconds since the clock's last update, on the `ntp` host and on the
/// `gpsd-stopped` one.
const NTP_HOST_QUIET: i64 = 1800;
const GPSD_STOPPED_FOR: i64 = 600;
/// The `backups` host's reachability of its PPS, its first 4 polls in.
const BACKUPS_PPS_REACH: u16 = 0o17;

/// Hours of readings when none are asked for.
const DEFAULT_HOURS: i64 = 48;
/// chronyd as an NTP server: its counters recorded this often, in
/// seconds, and its clients' requests per second, swinging with the
/// day around a mean, a few in a thousand dropped.
const SERVED_EVERY: i64 = 64;
const SERVED_MEAN: f64 = 24.0;
const SERVED_SWING: f64 = 14.0;
const SERVED_NOISE: f64 = 2.5;
const SERVED_DROPPED: f64 = 0.004;
/// The host's health a row this often, its clients counted this often,
/// and the pool's score this often, falling for a while near the end.
const HEALTH_EVERY: i64 = 64;
const CLIENTS_EVERY: i64 = 320;
const POOL_EVERY: i64 = 960;
const SATELLITES_EVERY: i64 = 320;

/// The internet's clients by country: a pool server in the
/// Netherlands, most of its clients nearby.  4,025 of the internet's
/// 4,065 (4,100 less the LAN's 35): 40 no database places.
const CLIENT_COUNTRIES: [(&str, u64); 16] = [
    ("NL", 1_480),
    ("DE", 820),
    ("BE", 390),
    ("GB", 260),
    ("FR", 210),
    ("US", 180),
    ("PL", 120),
    ("CH", 95),
    ("NO", 80),
    ("SE", 70),
    ("IT", 65),
    ("ES", 60),
    ("AT", 55),
    ("CN", 50),
    ("BR", 45),
    ("JP", 45),
];

/// Seconds between the appliances' reads.
const APPLIANCES_EVERY: i64 = 60;

/// The other NTP servers on the network, `CenterClick` appliances, named
/// as chronyd's sources for them: name, model, requests a second, mean
/// signal.
const APPLIANCES: [(&str, &str, f64, f64); 3] = [
    ("ntp1.example.net", "NTP390", 22.0, 44.0),
    ("ntp2.example.org", "NTP370", 9.0, 38.0),
    ("ntp4.example.net", "NTP250", 3.0, 41.0),
];

/// The synthetic receiver's place, whole degrees: the Netherlands.
const RECEIVER_PLACE: (i64, i64) = (52, 5);

/// Geostationary SBAS satellites as seen from [`RECEIVER_PLACE`]: number,
/// azimuth, elevation, signal.
const SBAS_SKY: [(i64, f64, f64, f64); 3] = [
    (123, 166.0, 30.0, 38.0),
    (126, 148.0, 26.0, 36.0),
    (136, 195.0, 29.0, 35.0),
];
const POOL_ADDRESS: &str = "2001:db8::123";
/// Seconds between clock updates, and between each server's samples.
const UPDATE_EVERY: i64 = 16;
const POLL_EVERY: i64 = 64;
/// Seconds between the synthetic daemon's polls, as the real one's by
/// default.
const POLL_INTERVAL: f64 = 1.0;
/// Seconds after each tempcomp reading its clock update is logged and
/// read out: a later second than the reading's, as chronyd's own come,
/// so the compensation in its frequency is known to be that reading's.
const READ_AFTER: i64 = 5;
/// A day, for the temperature's cycle.
const DAY: f64 = 86_400.0;
/// When, as a fraction of the span, chronyd is down and for how long,
/// and when the clock steps.
const OUTAGE_AT: f64 = 0.4;
const OUTAGE_FOR: i64 = 1800;
const STEP_AT: f64 = 0.7;
/// When, likewise, chronyd loses sync, how long it is unsynchronized,
/// and then on its local reference, in seconds: before the last six
/// hours, which the README's screenshots show.
const UNSYNCHRONIZED_AT: f64 = 0.6;
const UNSYNCHRONIZED_FOR: i64 = 50 * UPDATE_EVERY;
const LOCAL_FOR: i64 = 100 * UPDATE_EVERY;
/// `local`'s default stratum (chrony 4.8 `chrony.conf.adoc`).
const LOCAL_STRATUM: u16 = 10;
/// When, likewise, the removed server goes, and the NMEA refclock's
/// samples stop: both within the last day.
const REMOVED_AT: f64 = 0.85;
const SILENT_AT: f64 = 0.9;
/// Hours of `tracking.log` from before the daemon's first poll.
const LOG_ONLY_HOURS: i64 = 6;
/// When, as a fraction of the span, chronyd restarts with tracking.log
/// on and updates the clock every `SLOW_UPDATE_EVERY` s, the daemon
/// stopped for its first `SLOW_STOPPED_FOR` s; and when the clock is
/// back to updating every `UPDATE_EVERY` s.  Before the last six hours,
/// which the README's screenshots show.
const SLOW_AT: f64 = 0.78;
const SLOW_UNTIL: f64 = 0.86;
const SLOW_UPDATE_EVERY: i64 = 64;
const SLOW_STOPPED_FOR: i64 = 1200;
/// Seconds a clock update's reference time, its sample's, is before
/// chronyd logs the update: so the log and the daemon's rows are in
/// different buckets.
const REFERENCE_LAG: i64 = 23;
/// The tempcomp sensor's daily swing about its mean, in millidegrees, as
/// a Linux sensor reads, and its noise.
const TEMPERATURE_MEAN: f64 = 41_000.0;
const TEMPERATURE_SWING: f64 = 4_000.0;
const TEMPERATURE_NOISE: f64 = 50.0;
/// The clock's frequency, in ppm, at the mean temperature, and how it
/// follows the temperature, in ppm per millidegree and per millidegree
/// squared: a crystal's curve, slightly bent.
const FREQUENCY_MEAN: f64 = -12.4;
const FREQUENCY_SLOPE: f64 = 8.75e-5;
const FREQUENCY_BEND: f64 = -2e-9;
const FREQUENCY_NOISE: f64 = 0.002;
/// The tempcomp line the synthetic chronyd has: half the clock's slope
/// compensated, from the mean temperature, so its reported frequency
/// follows the temperature by half as much and a fit of the clock's own
/// must add the compensation back.
const TEMPCOMP_SLOPE: f64 = -FREQUENCY_SLOPE / 2.0;
const TEMPCOMP_SENSOR: &str = "/sys/devices/platform/coretemp.0/hwmon/hwmon2/temp1_input";
const TEMPCOMP_INTERVAL: &str = "30";
/// A gpsd receiver: a row this often, in seconds, while recording, on
/// the loop's grid, and its fix lost this far through the range for so
/// long.
const GNSS_EVERY: i64 = 4 * UPDATE_EVERY;
const GNSS_DEVICE: &str = "/dev/ttyACM0";
const FIX_LOST_AT: f64 = 0.3;
const FIX_LOST_FOR: i64 = 30 * GNSS_EVERY;
/// A PPS watched on a PTP clock's pin, as `--pps /dev/ptp2` names it:
/// flapping for a while, this far through the range, then its pulses
/// lost with the fix, for so long, a pulse a second.
const PPS_DEVICE: &str = "ptp2:0";
const PPS_FLAPPING_AT: f64 = 0.27;
const PPS_FLAPPING_FOR: i64 = 1800;
const PPS_FLAPPING_LOSSES: i64 = 5;
const PPS_FLAPPING_MISSED: i64 = 14;
const PPS_LOST_FOR: i64 = 1200;
/// Its satellites in view, and how many of them are used at most.
const SATELLITES_SEEN: i64 = 14;
const SATELLITES_USED: f64 = 9.0;
/// gpsd's TPV mode of a 3D fix and of none, and status of a
/// surveyed-in position.
const MODE_3D: i64 = 3;
const MODE_NO_FIX: i64 = 1;
const STATUS_TIME: i64 = 7;

/// A small, seeded generator: the same database every run.
struct Noise(u64);

impl Noise {
    /// Uniform in [0, 1).
    fn uniform(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Normal, mean 0, deviation `sigma`.
    fn normal(&mut self, sigma: f64) -> f64 {
        let (u, v) = (self.uniform().max(1e-12), self.uniform());
        sigma * (-2.0 * u.ln()).sqrt() * (TAU * v).cos()
    }
}

/// One source the clock is fed from.
struct Feed {
    address: Address,
    reference_id: u32,
    mode: SourceMode,
    name: &'static str,
    /// Typical offset and its noise, in seconds.
    bias: f64,
    jitter: f64,
    /// Round trip, for an NTP server.
    delay: f64,
    /// When, as a fraction of the span, chronyd removes it.
    removed: Option<f64>,
    /// When, likewise, its samples stop, and chronyd has none.
    silent: Option<f64>,
    /// Whether it has the `noselect` option.
    noselect: bool,
}

impl Feed {
    /// Whether it still has samples at `second` of a span from `start`.
    fn sampled(&self, second: i64, start: i64, span: i64) -> bool {
        [self.removed, self.silent]
            .into_iter()
            .flatten()
            .all(|at| second < start + (span as f64 * at) as i64)
    }
}

fn feeds() -> [Feed; 9] {
    [
        Feed {
            address: Address::ReferenceId(u32::from_be_bytes(*b"PPS\0")),
            reference_id: u32::from_be_bytes(*b"PPS\0"),
            mode: SourceMode::Refclock,
            name: "PPS",
            bias: 0.0,
            jitter: 2e-7,
            delay: 0.0,
            removed: None,
            silent: None,
            noselect: false,
        },
        Feed {
            address: Address::ReferenceId(u32::from_be_bytes(*b"NMEA")),
            reference_id: u32::from_be_bytes(*b"NMEA"),
            mode: SourceMode::Refclock,
            name: "NMEA",
            bias: 0.043,
            jitter: 2e-3,
            delay: 0.0,
            removed: None,
            silent: Some(SILENT_AT),
            noselect: true,
        },
        Feed {
            address: Address::Ip(IpAddr::from([192, 0, 2, 10])),
            reference_id: u32::from_be_bytes([192, 0, 2, 10]),
            mode: SourceMode::Client,
            name: "ntp1.example.net",
            bias: 4e-5,
            jitter: 3e-5,
            delay: 0.012,
            removed: None,
            silent: None,
            noselect: false,
        },
        Feed {
            address: Address::Ip(IpAddr::from([198, 51, 100, 20])),
            reference_id: u32::from_be_bytes([198, 51, 100, 20]),
            mode: SourceMode::Client,
            name: "ntp2.example.org",
            bias: -1.2e-4,
            jitter: 8e-5,
            delay: 0.031,
            removed: None,
            silent: None,
            noselect: false,
        },
        Feed {
            address: Address::Ip(IpAddr::from([192, 0, 2, 11])),
            reference_id: u32::from_be_bytes([192, 0, 2, 11]),
            mode: SourceMode::Client,
            name: "ntp4.example.net",
            bias: 2e-5,
            jitter: 4e-5,
            delay: 0.018,
            removed: None,
            silent: None,
            noselect: false,
        },
        Feed {
            address: Address::Ip(IpAddr::from([198, 51, 100, 21])),
            reference_id: u32::from_be_bytes([198, 51, 100, 21]),
            mode: SourceMode::Client,
            name: "time-a.long-hostname.example.org",
            bias: -6e-5,
            jitter: 1e-4,
            delay: 0.042,
            removed: None,
            silent: None,
            noselect: false,
        },
        Feed {
            address: Address::Ip(IpAddr::from([203, 0, 113, 31])),
            reference_id: u32::from_be_bytes([203, 0, 113, 31]),
            mode: SourceMode::Client,
            name: "b.ntp.example.com",
            bias: 9e-5,
            jitter: 6e-5,
            delay: 0.025,
            removed: None,
            silent: None,
            noselect: false,
        },
        Feed {
            address: Address::Ip(IpAddr::from([192, 0, 2, 12])),
            reference_id: u32::from_be_bytes([192, 0, 2, 12]),
            mode: SourceMode::Client,
            name: "clock.example.edu",
            bias: -3e-5,
            jitter: 5e-5,
            delay: 0.021,
            removed: None,
            silent: None,
            noselect: false,
        },
        Feed {
            address: Address::Ip(IpAddr::from([203, 0, 113, 30])),
            reference_id: u32::from_be_bytes([203, 0, 113, 30]),
            mode: SourceMode::Client,
            name: "ntp3.example.com",
            bias: 2.5e-4,
            jitter: 1.5e-4,
            delay: 0.054,
            removed: Some(REMOVED_AT),
            silent: None,
            noselect: false,
        },
    ]
}

/// A `tracking.log` line at `second`.
/// The sensor's temperature at `phase` of the day.
fn temperature_at(phase: f64) -> f64 {
    TEMPERATURE_MEAN + TEMPERATURE_SWING * phase.sin()
}

/// The clock's frequency at `temperature`, with noise.
fn frequency_at(temperature: f64, noise: &mut Noise) -> f64 {
    let from_mean = temperature - TEMPERATURE_MEAN;
    FREQUENCY_MEAN
        + FREQUENCY_SLOPE * from_mean
        + FREQUENCY_BEND * from_mean * from_mean
        + noise.normal(FREQUENCY_NOISE)
}

fn logged(second: i64, frequency: f64, noise: &mut Noise) -> Line {
    Line::Tracking(TrackingLine {
        at: Timestamp::new(second, 0).expect("in range"),
        reference: "PPS".to_owned(),
        stratum: 1,
        frequency,
        skew: 0.004 + noise.uniform() * 0.002,
        offset: noise.normal(3e-7),
        leap: 'N',
        combined_sources: 1,
        offset_sd: 3e-7,
        remaining_correction: noise.normal(1e-7),
        root_delay: 1e-9,
        root_dispersion: 1.5e-5 + noise.uniform() * 5e-6,
        max_error: 2e-5,
    })
}

/// The appliance the `appliance` host watches, and how often it is read.
const WATCHED: &str = "ntp1";
const WATCHED_EVERY: i64 = 60;
/// Where in its readings the watched appliance stops answering, and for
/// how long, seconds.
const WATCHED_LOST_AT: f64 = 0.7;
const WATCHED_LOST_FOR: i64 = 1200;

/// One of the watched appliance's NTP sources, as its peer table names
/// it, and how it behaves.
struct WatchedSource {
    tally: &'static str,
    remote: &'static str,
    refid: &'static str,
    stratum: i64,
    kind: &'static str,
    /// Seconds.
    poll: i64,
    /// Seconds: its delay, its mean offset and its offset's scatter.
    delay: f64,
    offset: f64,
    scatter: f64,
}

/// The watched appliance's NTP sources, in its peer table's order.
const WATCHED_SOURCES: [WatchedSource; 9] = [
    WatchedSource {
        tally: "x",
        remote: "PPS(3)",
        refid: ".HOLD.",
        stratum: 4,
        kind: "l",
        poll: 16,
        delay: 0.0,
        offset: 22e-6,
        scatter: 0.4e-6,
    },
    WatchedSource {
        tally: "o",
        remote: "PPS(0)",
        refid: ".PPS.",
        stratum: 0,
        kind: "l",
        poll: 16,
        delay: 0.0,
        offset: -0.4e-6,
        scatter: 0.6e-6,
    },
    WatchedSource {
        tally: "*",
        remote: "GPSD(0)",
        refid: ".GPS.",
        stratum: 7,
        kind: "l",
        poll: 16,
        delay: 0.0,
        offset: -32.9e-3,
        scatter: 10.0e-3,
    },
    WatchedSource {
        tally: "+",
        remote: "192.0.2.10",
        refid: ".PSM.",
        stratum: 1,
        kind: "u",
        poll: 256,
        delay: 0.24e-3,
        offset: -31e-6,
        scatter: 80e-6,
    },
    WatchedSource {
        tally: "+",
        remote: "192.0.2.12",
        refid: ".PPS.",
        stratum: 1,
        kind: "u",
        poll: 256,
        delay: 0.58e-3,
        offset: 41e-6,
        scatter: 40e-6,
    },
    WatchedSource {
        tally: "",
        remote: "ntppool.time.nl",
        refid: ".POOL.",
        stratum: 16,
        kind: "p",
        poll: 256,
        delay: 0.0,
        offset: 0.0,
        scatter: 0.0,
    },
    WatchedSource {
        tally: "+",
        remote: "2001:db8:712:94:198:159:15",
        refid: ".TMNL.",
        stratum: 1,
        kind: "u",
        poll: 256,
        delay: 9.7e-3,
        offset: -0.04e-3,
        scatter: 0.5e-3,
    },
    WatchedSource {
        tally: "+",
        remote: "198.51.100.154",
        refid: ".TMNL.",
        stratum: 1,
        kind: "u",
        poll: 256,
        delay: 5.45e-3,
        offset: 1.73e-3,
        scatter: 0.11e-3,
    },
    WatchedSource {
        tally: "-",
        remote: "198.51.100.156",
        refid: ".TMNL.",
        stratum: 1,
        kind: "u",
        poll: 256,
        delay: 5.75e-3,
        offset: 2.09e-3,
        scatter: 0.13e-3,
    },
];

/// The addresses the NTP Pool knows the watched appliance by, as an
/// NTP390's IPv4 and IPv6 are, and each one's usual score.
const WATCHED_POOL: [(&str, f64); 2] = [("192.0.2.11", 19.8), ("2001:db8:614a:5::11", 19.2)];

/// The `appliance` host: a `CenterClick` NTP390 watched alone for
/// `hours`, as chronymond's watch mode records it.
fn watched_appliance(
    log: &mut Log,
    path: &std::path::Path,
    hours: i64,
) -> Result<(), Box<dyn Error>> {
    let end = Timestamp::now().as_second();
    let span = hours * 3600;
    let start = end - span;
    let lost = start + (span as f64 * WATCHED_LOST_AT) as i64;
    let mut noise = Noise(0x9e37_79b9_7f4a_7c15);
    let mut served = ServerStats {
        timestamps: Some(ServerTimestamps::default()),
        ..ServerStats::default()
    };
    let started = Timestamp::new(start, 0)?;
    log.write(|batch| {
        batch.watched_appliance(WATCHED)?;
        let addresses: Vec<String> = WATCHED_POOL.iter().map(|(a, _)| (*a).to_owned()).collect();
        batch.pool_addresses(&addresses)?;
        // The LAN's own servers by name, as CHRONYMOND_SOURCE_NAMES has
        // them.
        batch.source_names(&[
            ("192.0.2.10".to_owned(), "ntp".to_owned()),
            ("192.0.2.12".to_owned(), "ntp2".to_owned()),
        ])?;
        batch.poll_interval(started, WATCHED_EVERY as f64)?;
        batch.receiver_place(WATCHED, RECEIVER_PLACE.0, RECEIVER_PLACE.1)
    })?;
    let mut second = start;
    while second <= end {
        let when = Timestamp::new(second, 0)?;
        let phase = (second as f64 % DAY) / DAY * TAU;
        let wobble = phase.sin();
        log.write(|batch| {
            if (lost..lost + WATCHED_LOST_FOR).contains(&second) {
                let why = "http://ntp1/json: io: Connection timed out";
                batch.status(when, ChronydState::Down, Some(why), None)?;
                return batch.appliance(
                    when,
                    &ApplianceStatus {
                        name: WATCHED.to_owned(),
                        error: Some(why.to_owned()),
                        ..ApplianceStatus::default()
                    },
                );
            }
            let rate = 580.0 + 250.0 * (phase - 1.2).sin() + noise.normal(15.0);
            let satellites: Vec<GnssSatellite> = ["GPS", "Galileo", "BeiDou", "GLONASS"]
                .iter()
                .enumerate()
                .flat_map(|(c, &name)| (0..9i64).map(move |n| (c, name, n)))
                .filter_map(|(c, name, n)| {
                    let orbit = second as f64 / 43_082.0 * TAU + n as f64 * 0.7 + c as f64 * 1.9;
                    let elevation = 85.0 * orbit.sin();
                    (elevation > 0.0).then(|| GnssSatellite {
                        constellation: name.to_owned(),
                        svid: n + 1 + c as i64 * 3,
                        azimuth: Some(((orbit * 57.3 + n as f64 * 40.0) % 360.0).round()),
                        elevation: Some(elevation.round()),
                        snr: (elevation > 8.0).then(|| (20.0 + elevation * 0.25).round()),
                        used: elevation > 15.0,
                    })
                })
                .collect();
            let used = satellites.iter().filter(|s| s.used).count() as i64;
            let snrs: Vec<f64> = satellites.iter().filter_map(|s| s.snr).collect();
            let snr_mean = snrs.iter().sum::<f64>() / snrs.len().max(1) as f64;
            batch.status(when, ChronydState::Up, None, None)?;
            batch.appliance(
                when,
                &ApplianceStatus {
                    name: WATCHED.to_owned(),
                    model: Some("NTP390".to_owned()),
                    version: Some("2.29.1".to_owned()),
                    uptime: Some(second - start + 1_000_000),
                    status: Some("good".to_owned()),
                    stratum: Some(1),
                    leap: Some("none".to_owned()),
                    clock_jitter: Some((0.6e-6 + 0.2e-6 * wobble + noise.normal(0.05e-6)).abs()),
                    system_jitter: Some((0.9e-6 + 0.2e-6 * wobble + noise.normal(0.05e-6)).abs()),
                    pll_frequency: Some(0.001 + noise.normal(0.0005)),
                    rx_rate: Some(rate),
                    tx_rate: Some(rate * 0.98),
                    clients: Some(255_530),
                    gnss_mode: Some("3d-fix".to_owned()),
                    sats_seen: Some(satellites.len() as i64),
                    sats_used: Some(used),
                    snr_mean: Some(snr_mean),
                    temperature: Some(61.0 + 2.0 * wobble),
                    power: None,
                    cpu: Some(0.25 + 0.05 * wobble),
                    memory_used: Some(173.0),
                    memory_total: Some(256.0),
                    board_temperature: Some(50.0 + 1.5 * wobble),
                    oscillator_temperature: Some(56.0 + 0.5 * wobble),
                    discipline: Some(52.26 + 0.3 * wobble),
                    pps_gps_stddev: Some((4.3 + noise.normal(0.4)).abs() * 1e-9),
                    pps_in_offset: Some((14.0 + 3.0 * wobble + noise.normal(1.0)) * 1e-9),
                    pps_out_offset: Some((1.3 + noise.normal(0.8)) * 1e-9),
                    pps_hold_offset: Some((3.5 + 2.0 * wobble + noise.normal(0.8)) * 1e-9),
                    pps_gps_frequency: Some(1.33 + noise.normal(0.02)),
                    pps_out_frequency: Some(1.31 + noise.normal(0.02)),
                    ptp_state: Some("MASTER".to_owned()),
                    power_status: Some("good".to_owned()),
                    clients_v4: Some(250_000),
                    clients_v6: Some(5_530),
                    ..ApplianceStatus::default()
                },
            )?;
            let received = (rate * WATCHED_EVERY as f64) as u64;
            served.ntp_received += received;
            if let Some(t) = served.timestamps.as_mut() {
                t.daemon_transmit += received * 98 / 100;
            }
            batch.server_stats(when, &served)?;
            batch.gnss(
                when,
                WATCHED,
                &Gnss {
                    mode: 3,
                    status: None,
                    satellites_used: Some(used),
                    satellites_seen: Some(satellites.len() as i64),
                    gdop: None,
                    pdop: None,
                    hdop: None,
                    vdop: None,
                    tdop: None,
                },
            )?;
            batch.gnss_satellites(when, WATCHED, &satellites)?;
            if (second - start) % POOL_EVERY == 0 {
                for &(address, usual) in &WATCHED_POOL {
                    // A few monitors scoring it, and more waiting to.
                    let monitors: Vec<PoolMonitor> = (0..12i64)
                        .map(|n| PoolMonitor {
                            id: n + 1,
                            name: format!("monitor{n:02}"),
                            kind: "monitor".to_owned(),
                            status: match n {
                                0..=3 => "active",
                                4..=5 => "testing",
                                11 => "reserve",
                                _ => "candidate",
                            }
                            .to_owned(),
                            score: Some(20.0 - n as f64 * 0.1),
                            avg_rtt: Some(5.0 + n as f64),
                            at: Some(when),
                            offset: Some((n as f64 - 6.0) * 1e-4),
                            rtt: Some(5.0 + n as f64),
                        })
                        .collect();
                    batch.pool_monitors(address, &monitors)?;
                    batch.pool_scores(
                        address,
                        &[PoolScore {
                            at: when,
                            score: usual - noise.normal(0.1).abs(),
                            step: 1.0,
                            offset: None,
                        }],
                    )?;
                }
            }
            let sources: Vec<ApplianceSource> = WATCHED_SOURCES
                .iter()
                .map(|w| {
                    let pool = w.kind == "p";
                    ApplianceSource {
                        tally: w.tally.to_owned(),
                        remote: w.remote.to_owned(),
                        refid: w.refid.to_owned(),
                        stratum: Some(w.stratum),
                        kind: Some(w.kind.to_owned()),
                        since: (!pool).then_some((second - start) % w.poll),
                        poll: Some(w.poll),
                        reach: Some(if pool { 0 } else { 0o377 }),
                        delay: Some(w.delay),
                        offset: Some(w.offset + 0.3 * w.scatter * wobble + noise.normal(w.scatter)),
                        jitter: Some((w.scatter + noise.normal(w.scatter / 5.0)).abs()),
                    }
                })
                .collect();
            batch.appliance_sources(when, WATCHED, &sources)?;
            let by: Vec<GnssConstellation> = ["GPS", "Galileo", "BeiDou", "GLONASS"]
                .iter()
                .map(|&name| {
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
                .collect();
            batch.gnss_constellations(when, WATCHED, &by)?;
            if (second - start) % CLIENTS_EVERY == 0 {
                let top: Vec<TopClient> = (0..12u64)
                    .map(|n| TopClient {
                        address: format!("198.51.100.{}", 10 + n * 7),
                        ntp_hits: 90_000 / (n + 1),
                        ntp_drops: 0,
                        interval: None,
                        last_ago: Some(n * 4),
                        local: false,
                    })
                    .collect();
                batch.clients(
                    when,
                    &ClientCounts {
                        clients: 255_530,
                        ipv4: 250_000,
                        ipv6: 5_530,
                        active: (180_000.0 + 40_000.0 * wobble) as u64,
                        window: 3600,
                        local: 3,
                        local_active: 3,
                    },
                    &top,
                )?;
            }
            Ok(())
        })?;
        second += WATCHED_EVERY;
    }
    println!(
        "wrote {hours} h of an appliance watched alone to {}",
        path.display()
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let usage = "usage: synthetic DATABASE [HOURS [pps|ntp|gpsd-stopped|backups|appliance]]";
    let path = PathBuf::from(args.next().ok_or(usage)?);
    let hours = args
        .next()
        .map(|h| h.to_string_lossy().parse::<i64>())
        .transpose()?
        .unwrap_or(DEFAULT_HOURS);
    let host = args
        .next()
        .map(|h| Host::parse(&h.to_string_lossy()).ok_or(usage))
        .transpose()?
        .unwrap_or(Host::Pps);
    let mut log = Log::open(&path)?;
    if host == Host::Appliance {
        return watched_appliance(&mut log, &path, hours);
    }
    let end = Timestamp::now().as_second();
    let span = hours * 3600;
    let start = end - span;
    let outage = start + (span as f64 * OUTAGE_AT) as i64;
    let step = start + (span as f64 * STEP_AT) as i64;
    let lost = start + (span as f64 * UNSYNCHRONIZED_AT) as i64 / UPDATE_EVERY * UPDATE_EVERY;
    let local = lost + UNSYNCHRONIZED_FOR;
    let regained = local + LOCAL_FOR;
    // On the grid of updates, so that the loop below meets them.
    let on_grid = |fraction: f64| {
        let after = (span as f64 * fraction) as i64;
        start + after / SLOW_UPDATE_EVERY * SLOW_UPDATE_EVERY
    };
    let fix_lost = start + (span as f64 * FIX_LOST_AT) as i64 / GNSS_EVERY * GNSS_EVERY;
    let fix_regained = fix_lost + FIX_LOST_FOR;
    let slow = on_grid(SLOW_AT);
    let resumed = slow + SLOW_STOPPED_FOR;
    let fast = on_grid(SLOW_UNTIL);
    let mut noise = Noise(0x2545_f491_4f6c_dd1d);
    let feeds = feeds();
    let at = |second: i64| Timestamp::new(second, 0);

    log.write(|batch| {
        let ids: Vec<i64> = feeds
            .iter()
            .map(|f| {
                batch.source(
                    at(start).expect("in range"),
                    f.address,
                    ReferenceId(f.reference_id),
                    f.mode,
                    Some(f.name),
                )
            })
            .collect::<Result<_, _>>()?;
        // The PPS's pulses numbered by the NMEA's time of day.
        batch.tempcomp(
            at(start).expect("in range"),
            Some(&Tempcomp {
                sensor: TEMPCOMP_SENSOR.to_owned(),
                interval: TEMPCOMP_INTERVAL.to_owned(),
                rest: format!("{TEMPERATURE_MEAN} 0 {TEMPCOMP_SLOPE} 0"),
            }),
        )?;
        batch.refclock_locks(&[RefclockLock {
            refclock: ReferenceId(feeds[0].reference_id),
            locked_to: ReferenceId(feeds[1].reference_id),
        }])?;
        batch.event(at(start).expect("in range"), EventKind::Boot, None, None)?;
        batch.event(
            at(start).expect("in range"),
            EventKind::DaemonStart,
            None,
            Some("synthetic"),
        )?;
        batch.poll_interval(at(start).expect("in range"), POLL_INTERVAL)?;
        let flapping = start + (span as f64 * PPS_FLAPPING_AT) as i64;
        let pps_lost = start + (span as f64 * FIX_LOST_AT) as i64;
        for (second, kind, detail) in [
            (flapping, EventKind::PpsFlapping, PPS_DEVICE.to_owned()),
            (
                flapping + PPS_FLAPPING_FOR,
                EventKind::PpsSteady,
                format!(
                    "{PPS_DEVICE}: {PPS_FLAPPING_MISSED} edges missed in {PPS_FLAPPING_LOSSES} losses"
                ),
            ),
            (pps_lost, EventKind::PpsLost, PPS_DEVICE.to_owned()),
            (
                pps_lost + PPS_LOST_FOR,
                EventKind::PpsBack,
                format!("{PPS_DEVICE}: {PPS_LOST_FOR} edges missed"),
            ),
        ] {
            batch.event(at(second).expect("in range"), kind, None, Some(&detail))?;
        }
        // A placeholder for a name not resolved yet, as the daemon once
        // stored one (`IPADDR_ID` 1, in hex) and its removal: never shown.
        let placeholder = batch.source(
            at(start).expect("in range"),
            Address::ReferenceId(1),
            ReferenceId(0),
            SourceMode::Client,
            None,
        )?;
        batch.event(
            at(start).expect("in range"),
            EventKind::SourceRemoved,
            Some(placeholder),
            Some("00000001"),
        )?;
        for second in (start - LOG_ONLY_HOURS * 3600..start).step_by(UPDATE_EVERY as usize) {
            let phase = (second as f64 % DAY) / DAY * TAU;
            let frequency = frequency_at(temperature_at(phase), &mut noise);
            batch.log_line(&logged(second, frequency, &mut noise))?;
        }
        let mut offset = 0.0_f64;
        let mut valid = vec![0_u32; feeds.len()];
        // Each feed's last `sources` report, and when it was removed.
        let mut reports: Vec<Option<SourceData>> = vec![None; feeds.len()];
        let mut removed: Vec<Option<i64>> = vec![None; feeds.len()];
        let mut down = false;
        let mut served = ServerStats {
            timestamps: Some(ServerTimestamps::default()),
            ..ServerStats::default()
        };
        let mut served_at = start;
        // Bytes received and sent since boot, as the host counts them.
        let (mut rx_bytes, mut tx_bytes) = (0_u64, 0_u64);
        for second in (start..=end).step_by(UPDATE_EVERY as usize) {
            let when = at(second).expect("in range");
            if (outage..outage + OUTAGE_FOR).contains(&second) {
                if !down {
                    batch.event(
                        when,
                        EventKind::ChronydDown,
                        None,
                        Some("io: Connection refused"),
                    )?;
                }
                down = true;
                continue;
            }
            if down {
                down = false;
                batch.event(when, EventKind::ChronydUp, None, None)?;
                batch.event(
                    when,
                    EventKind::ChronydRestart,
                    None,
                    Some("pid 812 to 1907"),
                )?;
                // Its counters start again with it.
                served = ServerStats {
                    timestamps: Some(ServerTimestamps::default()),
                    ..ServerStats::default()
                };
                served_at = second;
            }
            if second == slow {
                batch.event(when, EventKind::DaemonStop, None, None)?;
            }
            if second == resumed {
                batch.event(when, EventKind::DaemonStart, None, Some("synthetic"))?;
                batch.poll_interval(when, POLL_INTERVAL)?;
            }
            let recording = !(slow..resumed).contains(&second);
            if (second - start) % SERVED_EVERY == 0 && second > served_at {
                let phase = (second as f64 % DAY) / DAY * TAU;
                let rate = (SERVED_MEAN + SERVED_SWING * (phase - 1.2).sin()
                    + noise.normal(SERVED_NOISE))
                .max(0.0);
                let received = (rate * (second - served_at) as f64).round() as u64;
                let dropped = (received as f64 * SERVED_DROPPED).round() as u64;
                served_at = second;
                served.ntp_received += received;
                served.ntp_dropped += dropped;
                served.command_received += 64;
                served.ntp_interleaved += received / 20;
                if let Some(t) = served.timestamps.as_mut() {
                    t.daemon_receive += received;
                    t.daemon_transmit += received - dropped;
                }
                if recording {
                    batch.server_stats(at(second).expect("in range"), &served)?;
                }
            }
            if recording && (second - start) % HEALTH_EVERY == 0 {
                let phase = (second as f64 % DAY) / DAY * TAU;
                let busy = (SERVED_MEAN + SERVED_SWING * (phase - 1.2).sin()) / SERVED_MEAN;
                rx_bytes += (HEALTH_EVERY as f64 * 9_000.0 * busy) as u64;
                tx_bytes += (HEALTH_EVERY as f64 * 9_500.0 * busy) as u64;
                batch.host_health(
                    at(second).expect("in range"),
                    &HostHealth {
                        cpu_temperature: Some(46.0 + 5.0 * phase.sin() + noise.normal(0.4)),
                        load: [
                            (0.15 * busy + noise.normal(0.03)).max(0.0),
                            0.14 * busy,
                            0.12 * busy,
                        ],
                        memory_total: Some(4_096 * 1_048_576),
                        memory_available: Some((3_300.0 + noise.normal(20.0)) as u64 * 1_048_576),
                        rx_bytes,
                        tx_bytes,
                    },
                )?;
            }
            if recording && (second - start) % HEALTH_EVERY == 0 {
                let phase = (second as f64 % DAY) / DAY * TAU;
                let wobble = |n: f64| (phase * n).sin();
                let mut constellation = |name: &str, seen: f64, used: f64, snr: f64| GnssConstellation {
                    name: name.to_owned(),
                    seen: seen.round() as u64,
                    used: used.round() as u64,
                    snr_mean: Some(snr - 4.0 + noise.normal(0.6)),
                    snr_used_mean: (used >= 0.5).then(|| snr + noise.normal(0.6)),
                };
                let sky = [
                    constellation("GPS", 11.0 + 2.0 * wobble(3.0), 9.0 + 2.0 * wobble(3.0), 41.0),
                    constellation("SBAS", 3.0, 0.0, 37.0),
                    constellation("Galileo", 8.0 + 2.0 * wobble(5.0), 7.0 + 2.0 * wobble(5.0), 39.5),
                    constellation("BeiDou", 6.0 + wobble(2.0), 4.0 + wobble(2.0), 36.0),
                    constellation("GLONASS", 7.0 + 1.5 * wobble(4.0), 5.0 + 1.5 * wobble(4.0), 35.0),
                ];
                batch.gnss_constellations(at(second).expect("in range"), GNSS_DEVICE, &sky)?;
            }
            if recording && (second - start) % SATELLITES_EVERY == 0 {
                // Satellites on slow circles across the sky, their signal
                // weaker low down and blocked to the north-east, as an
                // antenna by a wall would see them.
                let hours = (second - start) as f64 / 3600.0;
                let satellites: Vec<GnssSatellite> = (0..22_i64)
                    .filter_map(|n| {
                        let (name, svid) = match n % 4 {
                            0 => ("GPS", 2 + n),
                            1 => ("Galileo", 3 + n),
                            2 => ("GLONASS", 1 + n),
                            _ => ("BeiDou", 5 + n),
                        };
                        let phase = n as f64 * 1.7 + hours * TAU / 12.0 * (0.8 + 0.02 * n as f64);
                        let elevation = 75.0 * phase.sin();
                        if elevation < 0.0 {
                            return None;
                        }
                        // An arc: across about 120 degrees of azimuth as it
                        // rises and sets.
                        let pass = phase.rem_euclid(TAU) / std::f64::consts::PI;
                        let azimuth = (n as f64 * 47.0 + 120.0 * pass).rem_euclid(360.0);
                        let blocked = (20.0..80.0).contains(&azimuth) && elevation < 40.0;
                        let snr = if blocked {
                            None
                        } else {
                            Some((22.0 + elevation * 0.3 + noise.normal(1.5)).round())
                        };
                        Some(GnssSatellite {
                            constellation: name.to_owned(),
                            svid,
                            azimuth: Some(azimuth.round()),
                            elevation: Some(elevation.round()),
                            snr,
                            used: snr.is_some_and(|s| s > 28.0),
                        })
                    })
                    .chain(SBAS_SKY.iter().map(|&(svid, azimuth, elevation, snr)| GnssSatellite {
                        constellation: "SBAS".to_owned(),
                        svid,
                        azimuth: Some(azimuth),
                        elevation: Some(elevation),
                        snr: Some(snr),
                        used: false,
                    }))
                    .collect();
                batch.gnss_satellites(at(second).expect("in range"), GNSS_DEVICE, &satellites)?;
                batch.receiver_place(GNSS_DEVICE, RECEIVER_PLACE.0, RECEIVER_PLACE.1)?;
            }
            if recording && (second - start) % CLIENTS_EVERY == 0 {
                let phase = (second as f64 % DAY) / DAY * TAU;
                let active = (900.0 + 500.0 * (phase - 1.2).sin() + noise.normal(30.0)) as u64;
                let top: Vec<TopClient> = (0..12u64)
                    .map(|n| TopClient {
                        address: if n % 3 == 2 {
                            format!("2001:db8:{:x}::{:x}", 40 + n, n + 1)
                        } else {
                            format!("198.51.100.{}", 10 + n * 7)
                        },
                        ntp_hits: 48_000 / (n + 1) + n * 13,
                        ntp_drops: if n == 0 { 212 } else { 0 },
                        interval: Some(if n < 2 { 4 } else { 6 }),
                        last_ago: Some(n * 3 + 1),
                        local: n % 2 == 1,
                    })
                    .collect();
                batch.clients(
                    at(second).expect("in range"),
                    &ClientCounts {
                        clients: 4_100,
                        ipv4: 2_870,
                        ipv6: 1_230,
                        active,
                        window: CLIENTS_EVERY as u64,
                        local: 35,
                        local_active: 33,
                    },
                    &top,
                )?;
                let countries: Vec<ClientCountry> = CLIENT_COUNTRIES
                    .iter()
                    .map(|&(country, clients)| ClientCountry {
                        country: country.to_owned(),
                        clients,
                        active: clients * active / 4_100,
                    })
                    .collect();
                batch.client_countries(
                    at(second).expect("in range"),
                    &countries,
                    "DBIP-Country-Lite, built 2026-12-01",
                )?;
            }
            if (second - start) % APPLIANCES_EVERY == 0 {
                let phase = (second - start) as f64 / 86_400.0 * std::f64::consts::TAU;
                for (n, &(name, model, rate, snr)) in APPLIANCES.iter().enumerate() {
                    let wobble = (phase + n as f64).sin();
                    // The NTP370's antenna loses its view for a while
                    // in the afternoon, and it steps down to stratum 2.
                    let lost = n == 1 && (0.58..0.6).contains(&(phase / std::f64::consts::TAU));
                    batch.appliance(
                        at(second).expect("in range"),
                        &ApplianceStatus {
                            name: name.to_owned(),
                            model: Some(model.to_owned()),
                            version: Some("2.28.4".to_owned()),
                            uptime: Some(second - start + 900_000),
                            status: Some(if lost { "no-gps" } else { "good" }.to_owned()),
                            stratum: Some(if lost { 2 } else { 1 }),
                            leap: Some("none".to_owned()),
                            clock_jitter: Some(1.5e-6 + 0.5e-6 * wobble),
                            system_jitter: Some(2.0e-6 + 0.8e-6 * wobble),
                            pll_frequency: Some(-20.0 + n as f64 * 7.0 + 0.3 * wobble),
                            rx_rate: Some(rate * (1.0 + 0.3 * (phase - 1.2).sin())),
                            tx_rate: Some(rate * (1.0 + 0.3 * (phase - 1.2).sin())),
                            clients: Some((rate * 40.0) as i64),
                            gnss_mode: Some("3d-fix".to_owned()),
                            sats_seen: Some(26 + n as i64),
                            sats_used: Some(if lost { 0 } else { 14 + (3.0 * wobble) as i64 }),
                            snr_mean: Some(snr + 2.0 * wobble),
                            temperature: Some(42.0 + n as f64 * 3.0 + 2.0 * wobble),
                            power: Some(11.8),
                            cpu: Some(0.05 + 0.02 * wobble),
                            memory_used: Some(240.0),
                            memory_total: Some(512.0),
                            ..ApplianceStatus::default()
                        },
                    )?;
                }
            }
            if (second - start) % POOL_EVERY == 0 {
                let fraction = (second - start) as f64 / span as f64;
                let score = if (0.55..0.62).contains(&fraction) {
                    20.0 - 60.0 * (fraction - 0.55) / 0.07
                } else if (0.62..0.75).contains(&fraction) {
                    (-40.0 + 60.0 * (fraction - 0.62) / 0.13).min(20.0)
                } else {
                    20.0 - noise.normal(0.05).abs()
                };
                batch.pool_monitors(
                    POOL_ADDRESS,
                    &[
                    PoolMonitor {
                        id: 24,
                        name: "recentmedian".to_owned(),
                        kind: "score".to_owned(),
                        status: "active".to_owned(),
                        score: Some(score),
                        avg_rtt: None,
                        at: at(second).ok(),
                        offset: None,
                        rtt: None,
                    },
                    PoolMonitor {
                        id: 85,
                        name: "deksf1-1a6a7hp".to_owned(),
                        kind: "monitor".to_owned(),
                        status: "active".to_owned(),
                        score: Some(score),
                        avg_rtt: Some(11.3),
                        at: at(second).ok(),
                        offset: Some(0.000_002_5),
                        rtt: Some(11.2),
                    },
                    PoolMonitor {
                        id: 517,
                        name: "uslax1-2b9c".to_owned(),
                        kind: "monitor".to_owned(),
                        status: "testing".to_owned(),
                        score: Some(19.2),
                        avg_rtt: Some(152.4),
                        at: at(second).ok(),
                        offset: Some(-0.000_31),
                        rtt: Some(150.9),
                    },
                ],
                )?;
                batch.pool_scores(
                    POOL_ADDRESS,
                    &[PoolScore {
                        at: at(second).expect("in range"),
                        score,
                        step: 1.0,
                        offset: None,
                    }],
                )?;
            }
            let updated =
                !(slow..fast).contains(&second) || (second - slow) % SLOW_UPDATE_EVERY == 0;
            let phase = (second as f64 % DAY) / DAY * TAU;
            let temperature = temperature_at(phase) + noise.normal(TEMPERATURE_NOISE);
            let compensation = TEMPCOMP_SLOPE * (temperature - TEMPERATURE_MEAN);
            // What chronyd reports: the clock's own, less what tempcomp
            // already corrects.
            let frequency = frequency_at(temperature_at(phase), &mut noise) + compensation;
            if updated && second >= slow {
                batch.log_line(&logged(second + READ_AFTER, frequency, &mut noise))?;
            }
            batch.log_line(&Line::Tempcomp(TempcompLine {
                at: when,
                temperature,
                compensation,
            }))?;
            for (reference, bias, jitter) in [("PPS", 0.0, 2e-8), ("NMEA", 0.043, 2e-3)] {
                let feed = feeds.iter().find(|f| f.name == reference);
                if feed.is_some_and(|f| !f.sampled(second, start, span)) {
                    continue;
                }
                let cooked = bias + noise.normal(jitter) + offset;
                batch.log_line(&Line::Refclock(RefclockLine {
                    at: when,
                    reference: reference.to_owned(),
                    driver_polls: Some(0),
                    leap: 'N',
                    pulse: Some(reference == "PPS"),
                    raw_offset: Some(cooked + noise.normal(jitter)),
                    cooked_offset: cooked,
                    dispersion: jitter,
                }))?;
            }
            if !recording {
                continue;
            }
            if (second - start) % GNSS_EVERY == 0 {
                let fix = !(fix_lost..fix_regained).contains(&second);
                if second == fix_lost {
                    batch.event(
                        when,
                        EventKind::FixLost,
                        None,
                        Some(&format!("{GNSS_DEVICE}: mode {MODE_NO_FIX}, status -")),
                    )?;
                }
                if second == fix_regained {
                    batch.event(
                        when,
                        EventKind::FixRegained,
                        None,
                        Some(&format!(
                            "{GNSS_DEVICE}: mode {MODE_3D}, status {STATUS_TIME}"
                        )),
                    )?;
                }
                let used = (SATELLITES_USED - 2.0 * phase.cos().abs()).round() as i64;
                let dop = |base: f64| ((base + 0.2 * phase.sin()) * 10.0).round() / 10.0;
                batch.gnss(
                    when,
                    GNSS_DEVICE,
                    &Gnss {
                        mode: if fix { MODE_3D } else { MODE_NO_FIX },
                        status: fix.then_some(STATUS_TIME),
                        satellites_used: Some(if fix { used } else { 0 }),
                        satellites_seen: Some(SATELLITES_SEEN),
                        gdop: Some(dop(2.1)),
                        pdop: Some(dop(1.8)),
                        hdop: Some(dop(0.9)),
                        vdop: Some(dop(1.6)),
                        tdop: Some(dop(1.0)),
                    },
                )?;
            }
            offset = 0.6 * offset + noise.normal(3e-7);
            let stepped = (step..step + UPDATE_EVERY).contains(&second);
            if stepped {
                offset = 0.18;
                batch.event(when, EventKind::Step, None, Some("0.18 s"))?;
            }
            let synchronized = !(lost..regained).contains(&second);
            let interval = if (slow..fast).contains(&second) {
                SLOW_UPDATE_EVERY
            } else {
                UPDATE_EVERY
            };
            let tracking = Tracking {
                reference_id: ReferenceId(feeds[0].reference_id),
                // chronyd's tracking leaves a refclock's address
                // unspecified.
                address: Address::Unspecified,
                stratum: 1,
                leap: Leap::Normal,
                reference_time: at(second - REFERENCE_LAG).expect("in range"),
                current_correction: Seconds::new(offset * 0.5),
                last_offset: Seconds::new(offset),
                rms_offset: Seconds::new(4e-7 + offset.abs() * 0.1),
                frequency: Ppm::new(frequency),
                residual_frequency: Ppm::new(noise.normal(0.001)),
                skew: Ppm::new(0.004 + noise.uniform() * 0.002),
                root_delay: Seconds::new(1e-9),
                root_dispersion: Seconds::new(1.5e-5 + noise.uniform() * 5e-6),
                last_update_interval: Seconds::new(interval as f64),
            };
            // As the daemon records it: a leap change to unsynchronized
            // and back, then on the local reference, a reference change
            // each time, and no update between (`REF_SetUnsynchronised`,
            // chrony 4.8 `reference.c:1078`; `REF_GetReferenceParams`,
            // `reference.c:1184`).
            let unsynchronized = Tracking {
                reference_id: ReferenceId(0),
                stratum: 0,
                leap: Leap::Unsynchronized,
                reference_time: Timestamp::UNIX_EPOCH,
                ..tracking
            };
            let on_local = Tracking {
                reference_id: ReferenceId::LOCAL,
                stratum: LOCAL_STRATUM,
                ..tracking
            };
            if second == lost {
                batch.leap_change(when, Leap::Normal, Leap::Unsynchronized)?;
                batch.reference_change(when, &tracking, &unsynchronized)?;
            }
            if second == local {
                batch.leap_change(when, Leap::Unsynchronized, Leap::Normal)?;
                batch.reference_change(when, &unsynchronized, &on_local)?;
            }
            if second == regained {
                batch.reference_change(when, &on_local, &tracking)?;
            }
            if updated && synchronized {
                batch.tracking(at(second + READ_AFTER).expect("in range"), &tracking)?;
                batch.tracking_report(when, &tracking)?;
            }
            for (n, f) in feeds.iter().enumerate() {
                if removed[n].is_none() && f.removed.is_some() && !f.sampled(second, start, span) {
                    removed[n] = Some(second);
                    batch.event(
                        when,
                        EventKind::SourceRemoved,
                        Some(ids[n]),
                        Some(&f.address.to_string()),
                    )?;
                }
                if !f.sampled(second, start, span) {
                    continue;
                }
                let every = if f.mode == SourceMode::Refclock {
                    UPDATE_EVERY
                } else {
                    POLL_EVERY
                };
                if (second - start) % every != 0 {
                    continue;
                }
                valid[n] += 1;
                let measured = f.bias + noise.normal(f.jitter) + offset;
                let delay = f.delay * (1.0 + noise.uniform() * 0.3);
                let data = SourceData {
                    address: f.address,
                    poll: if f.mode == SourceMode::Refclock { 4 } else { 6 },
                    stratum: if f.mode == SourceMode::Refclock { 0 } else { 1 },
                    // chronyd never selects a `noselect` source, and
                    // reports it as not selectable (`sources.c`, 4.9).
                    state: if n == 0 {
                        SourceState::Selected
                    } else if f.noselect {
                        SourceState::Nonselectable
                    } else {
                        SourceState::NotCombined
                    },
                    mode: f.mode,
                    reachability: 0o377,
                    since_sample: Some(Duration::ZERO),
                    original_latest_measurement: Seconds::new(measured),
                    latest_measurement: Seconds::new(measured),
                    latest_measurement_error: Seconds::new(f.jitter + delay / 2.0),
                };
                batch.source_sample(when, ids[n], &data)?;
                reports[n] = Some(data);
                batch.source_stats(
                    when,
                    ids[n],
                    &SourceStats {
                        reference_id: ReferenceId(f.reference_id),
                        address: f.address,
                        samples: 16 + valid[n] % 8,
                        runs: 6,
                        span: Duration::from_secs((16 * every) as u64),
                        standard_deviation: Seconds::new(f.jitter * (0.8 + noise.uniform() * 0.4)),
                        residual_frequency: Ppm::new(noise.normal(f.jitter * 1e3)),
                        skew: Ppm::new(f.jitter * 2e3 * (0.5 + noise.uniform())),
                        estimated_offset: Seconds::new(f.bias + noise.normal(f.jitter / 4.0)),
                        estimated_offset_error: Seconds::new(f.jitter / 3.0),
                    },
                )?;
                batch.selection(
                    when,
                    ids[n],
                    &SelectData {
                        reference_id: ReferenceId(f.reference_id),
                        address: f.address,
                        state: if n == 0 {
                            '*'
                        } else if f.noselect {
                            'N'
                        } else {
                            '-'
                        },
                        authenticated: false,
                        leap: Leap::Normal,
                        configured_options: SelectOptions {
                            noselect: f.noselect,
                            prefer: n == 0,
                            ..SelectOptions::default()
                        },
                        effective_options: SelectOptions {
                            noselect: f.noselect,
                            prefer: n == 0,
                            ..SelectOptions::default()
                        },
                        last_sample_ago: Duration::ZERO,
                        score: if n == 0 {
                            1.0
                        } else {
                            2.0 + noise.uniform() * 3.0
                        },
                        low_limit: Seconds::new(measured - f.jitter * 3.0),
                        high_limit: Seconds::new(measured + f.jitter * 3.0),
                    },
                )?;
                if f.mode == SourceMode::Client {
                    batch.ntp_sample(
                        when,
                        ids[n],
                        &NtpData {
                            remote_address: f.address,
                            local_address: Address::Ip(IpAddr::from([192, 0, 2, 1])),
                            remote_port: 123,
                            leap: 0,
                            version: 4,
                            mode: 4,
                            stratum: 1,
                            poll: 6,
                            precision: -24,
                            root_delay: Seconds::new(1e-5),
                            root_dispersion: Seconds::new(2e-5),
                            reference_id: ReferenceId(u32::from_be_bytes(*b"GPS\0")),
                            reference_time: when,
                            offset: Seconds::new(measured),
                            peer_delay: Seconds::new(delay),
                            peer_dispersion: Seconds::new(f.jitter / 2.0),
                            response_time: Seconds::new(2e-5),
                            jitter_asymmetry: 0.0,
                            tests: 0x3ff,
                            interleaved: false,
                            authenticated: false,
                            transmit_timestamp_source: 'K',
                            receive_timestamp_source: 'K',
                            total_transmitted: valid[n],
                            total_received: valid[n],
                            total_valid: valid[n],
                            total_good: valid[n],
                            timestamps: None,
                        },
                    )?;
                }
            }
        }
        for (n, f) in feeds.iter().enumerate() {
            let seen = at(removed[n].unwrap_or(end)).expect("in range");
            batch.source(
                seen,
                f.address,
                ReferenceId(f.reference_id),
                f.mode,
                Some(f.name),
            )?;
            let Some(last) = reports[n] else {
                continue;
            };
            // What chronyd reports of a source whose samples stopped:
            // reach run down to 0, and no sample (`SST_DoSourceReport`).
            let report = match f.silent {
                Some(_) => SourceData {
                    state: SourceState::Nonselectable,
                    stratum: 0,
                    reachability: 0,
                    since_sample: None,
                    ..last
                },
                None => last,
            };
            batch.source_report(seen, ids[n], &report)?;
        }
        end_as(batch, host, end, &feeds, &ids, &reports)?;
        batch.status(
            at(end).expect("in range"),
            ChronydState::Up,
            None,
            Some(1907),
        )?;
        Ok(())
    })?;
    eprintln!(
        "wrote {hours} h of synthetic readings to {}",
        path.display()
    );
    Ok(())
}

/// End the readings as `host` would: its sources' last reports, the
/// clock's last update, and what the watchers find, at `end`, over
/// what the run wrote.  `reports` is each feed's last.
fn end_as(
    batch: &Batch<'_>,
    host: Host,
    end: i64,
    feeds: &[Feed],
    ids: &[i64],
    reports: &[Option<SourceData>],
) -> chronymon_log::error::Result<()> {
    let at = |second: i64| Timestamp::new(second, 0).expect("in range");
    let index = |name: &str| feeds.iter().position(|f| f.name == name).expect("a feed");
    let (pps, nmea) = (index("PPS"), index("NMEA"));
    // Each source's report as it ends: `selected` chronyd's choice, and
    // a reachability for some.
    let report = |selected: usize, reach: &[(usize, u16)]| -> chronymon_log::error::Result<()> {
        for (n, last) in reports.iter().enumerate() {
            let Some(last) = last else { continue };
            let state = if n == selected {
                SourceState::Selected
            } else if feeds[n].noselect {
                SourceState::Nonselectable
            } else {
                SourceState::NotCombined
            };
            let reachability = reach
                .iter()
                .find(|(r, _)| *r == n)
                .map_or(last.reachability, |(_, reach)| *reach);
            let state = if reachability == 0 && n != selected {
                SourceState::Nonselectable
            } else {
                state
            };
            batch.source_report(
                at(end),
                ids[n],
                &SourceData {
                    state,
                    reachability,
                    ..*last
                },
            )?;
        }
        Ok(())
    };
    // The clock's last update, `quiet` seconds ago, from `feed`.
    let tracking = |feed: &Feed, stratum: u16, quiet: i64, interval: i64| Tracking {
        reference_id: ReferenceId(feed.reference_id),
        address: match feed.mode {
            SourceMode::Refclock => Address::Unspecified,
            _ => feed.address,
        },
        stratum,
        leap: Leap::Normal,
        reference_time: at(end - quiet),
        current_correction: Seconds::new(1e-6),
        last_offset: Seconds::new(2e-6),
        rms_offset: Seconds::new(4e-5),
        frequency: Ppm::new(-12.4),
        residual_frequency: Ppm::new(0.001),
        skew: Ppm::new(0.05),
        root_delay: Seconds::new(0.02),
        root_dispersion: Seconds::new(0.004),
        last_update_interval: Seconds::new(interval as f64),
    };
    match host {
        // Its own readings, by `watched_appliance`: never here.
        Host::Pps | Host::Appliance => Ok(()),
        Host::Ntp => {
            let selected = index("time-a.long-hostname.example.org");
            for n in [pps, nmea] {
                batch.event(
                    at(end - NTP_HOST_QUIET * 2),
                    EventKind::SourceRemoved,
                    Some(ids[n]),
                    Some(&feeds[n].address.to_string()),
                )?;
            }
            report(selected, &[(selected, NTP_HOST_REACH)])?;
            batch.tracking_report(
                at(end),
                &tracking(&feeds[selected], 2, NTP_HOST_QUIET, NTP_HOST_POLL),
            )
        }
        Host::GpsdStopped => {
            batch.event(
                at(end - GPSD_STOPPED_FOR),
                EventKind::GpsdDown,
                None,
                Some("gpsd closed the connection"),
            )?;
            batch.troubles(&[Trouble {
                kind: EventKind::GpsdDown,
                owner: "gpsd".to_owned(),
            }])?;
            report(pps, &[(pps, 0), (nmea, 0)])?;
            batch.tracking_report(
                at(end),
                &tracking(&feeds[pps], 1, GPSD_STOPPED_FOR, UPDATE_EVERY),
            )
        }
        Host::Backups => {
            let selected = index("ntp1.example.net");
            report(selected, &[(pps, BACKUPS_PPS_REACH)])?;
            batch.tracking_report(
                at(end),
                &tracking(&feeds[selected], 2, UPDATE_EVERY, POLL_EVERY),
            )
        }
    }
}
