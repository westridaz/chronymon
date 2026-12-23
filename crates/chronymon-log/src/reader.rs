//! Reading the database, for the web view.
//!
//! Opened read-only, and never created: a missing database is the
//! daemon not having run yet, which the page says, rather than an empty
//! file this side made.
//!
//! Read-only all the way down, the WAL's files included.  A reader that
//! may write the directory creates `-wal` and `-shm` of its own when the
//! daemon is not running, owned by the web view's user, and the daemon,
//! another user, then cannot open its database at all: seen, in a
//! container, as "unable to open database file".  So the web view has
//! no write access to the directory, and while the daemon is not running
//! -- no `-wal` beside the database, since SQLite removes it on the last
//! clean close -- the file is opened `immutable`, which needs no WAL
//! index.  While it runs, its own `-shm` is read as it is (SQLite's
//! read-only WAL, from 3.22).
//!
//! `immutable` is safe only while nothing writes the file, and the
//! daemon may start while a connection is open.  Its writes go to its
//! new WAL, which the connection does not read; only a checkpoint
//! writes the file.  So [`Reader::read`] notes the file's inode, length
//! and modification time before opening, reads, and reads again with a
//! new connection if they changed: a checkpoint changes the time before
//! the data (Linux updates it before copying a write in).
//!
//! Bucketed in SQL rather than by the caller, so a year costs what a
//! day does to send and draw.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::net::IpAddr;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::path::PathBuf;

use chronymon::event::EventKind;
use chronymon_control::report::Leap;
use chronymon_control::report::ReferenceId;
use chronymon_control::report::SourceMode;
use rusqlite::Connection;
use rusqlite::OpenFlags;
use rusqlite::OptionalExtension as _;
use rusqlite::params;
use rusqlite::types::Value;

use crate::error::Error;
use crate::error::Result;
use crate::schema::CHRONY_CONFIG_ERROR;
use crate::schema::COMMIT_INTERVAL;
use crate::schema::GEOIP_DATABASE;
use crate::schema::POOL_ADDRESS;
use crate::schema::POOL_ADDRESSES;
use crate::schema::RECEIVER_PLACE;
use crate::schema::REFCLOCK_LOCKS;
use crate::schema::RETENTION_DAYS;
use crate::schema::RefclockLock;
use crate::schema::SOURCE_NAMES;
use crate::schema::TEMPCOMP;
use crate::schema::TEMPCOMP_SINCE;
use crate::schema::TROUBLES;
use crate::schema::Tempcomp;
use crate::schema::Trouble;
use crate::schema::WATCHED_APPLIANCE;
use crate::text;

/// Fewest buckets worth drawing, and the most a chart can show.
pub const MIN_POINTS: usize = 16;
/// See [`MIN_POINTS`].
pub const MAX_POINTS: usize = 5000;

/// How many empty buckets in a row, at least, make a gap worth breaking
/// a line at: a hole in a once-a-second series is a few buckets, and
/// smaller ones are buckets that simply fell between readings.
const GAP_BUCKETS: i64 = 4;

/// How many times the series' own typical spacing a hole must be to
/// break the line.  Sources are sampled every 64 s or more, which at an
/// hour's zoom leaves dozens of empty buckets between every two samples;
/// those are the cadence, not a gap.
const GAP_SPACINGS: i64 = 3;

/// Nanoseconds in a second.
const NANOSECONDS: f64 = 1e9;

/// The table of chronyd's latest `sources` report of each source, from
/// schema [`SOURCE_REPORT`](crate::schema::SOURCE_REPORT).
const REPORT: &str = "source_report";

/// The table of chronyd's latest `tracking` report, from schema
/// [`TRACKING_REPORT`](crate::schema::TRACKING_REPORT).
const TRACKING_REPORT: &str = "tracking_report";

/// The latest time a window may reach, unix seconds: 2255, short of the
/// 2262 at which 64 bits of nanoseconds run out, with room for the
/// bucket arithmetic.
const LATEST: f64 = 9e9;

/// A table the web view charts, and the columns of it that it may.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Table {
    /// The local clock, `tracking`.
    Tracking,
    /// Sources' samples, `sources`.
    SourceSample,
    /// Sources' regressions, `sourcestats`.
    SourceStats,
    /// NTP sources' packets, `ntpdata`.
    NtpSample,
    /// Sources' selection, `selectdata`.
    Selection,
    /// The local clock, from `tracking.log`: to the second and four
    /// significant digits, but from before the daemon ran.
    LogTracking,
    /// NTP sources' packets, from `measurements.log`.
    LogMeasurement,
    /// Sources' regressions, from `statistics.log`, frequencies as
    /// fractions rather than ppm.
    LogStatistics,
    /// Refclocks' samples, from `refclocks.log`, the only record of them.
    RefclockSample,
    /// Temperature compensation, from `tempcomp.log`, likewise.
    TempcompSample,
    /// What gpsd says of each receiver.
    Gnss,
}

/// Which source's rows a per-source table is asked for: by the
/// daemon's ID, or by the address or reference a log names it by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    /// A row of `source`.
    Id(i64),
    /// An address, or a refclock's reference such as `PPS`.
    Name(String),
}

impl Key {
    fn value(key: Option<&Self>) -> Value {
        match key {
            None => Value::Null,
            Some(Self::Id(id)) => Value::Integer(*id),
            Some(Self::Name(name)) => Value::Text(name.clone()),
        }
    }
}

impl Table {
    /// Every chartable table.
    pub const ALL: [Self; 11] = [
        Self::Tracking,
        Self::SourceSample,
        Self::SourceStats,
        Self::NtpSample,
        Self::Selection,
        Self::LogTracking,
        Self::LogMeasurement,
        Self::LogStatistics,
        Self::RefclockSample,
        Self::TempcompSample,
        Self::Gnss,
    ];

    /// Its name, as the schema and the web view's requests have it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Tracking => "tracking",
            Self::SourceSample => "source_sample",
            Self::SourceStats => "source_stats",
            Self::NtpSample => "ntp_sample",
            Self::Selection => "selection",
            Self::LogTracking => "log_tracking",
            Self::LogMeasurement => "log_measurement",
            Self::LogStatistics => "log_statistics",
            Self::RefclockSample => "refclock_sample",
            Self::TempcompSample => "tempcomp_sample",
            Self::Gnss => "gnss",
        }
    }

    /// The table named `name`.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|table| table.name() == name)
    }

    /// The column each row is placed in time by: when the update or
    /// the sample happened, where the table knows, else when it was
    /// read.
    const fn time(self) -> &'static str {
        match self {
            Self::Tracking => "reference_time",
            Self::SourceSample => "sample_time",
            _ => "at",
        }
    }

    /// The column naming whose a row is, for a per-source table.
    pub const fn key(self) -> Option<&'static str> {
        match self {
            Self::Tracking | Self::LogTracking | Self::TempcompSample => None,
            Self::SourceSample | Self::SourceStats | Self::NtpSample | Self::Selection => {
                Some("source_id")
            }
            Self::LogMeasurement | Self::LogStatistics => Some("source"),
            Self::RefclockSample => Some("reference"),
            Self::Gnss => Some("device"),
        }
    }

    /// Whether its rows are a source's.
    pub const fn per_source(self) -> bool {
        self.key().is_some()
    }

    /// Whether its rows are keyed by the daemon's source IDs, rather
    /// than the names a log gives.
    pub const fn by_id(self) -> bool {
        matches!(
            self,
            Self::SourceSample | Self::SourceStats | Self::NtpSample | Self::Selection
        )
    }

    /// Whether the daemon writes it, a row whenever what chronyd reports
    /// changes, while it records: a hole in it then is nothing having
    /// changed, not a gap.
    const fn recorded(self) -> bool {
        matches!(self, Self::Tracking | Self::Gnss) || self.by_id()
    }

    /// The numeric columns that may be charted.  Checked against this
    /// before reaching the SQL, which is interpolated, so a request
    /// cannot name an arbitrary expression.
    pub const fn columns(self) -> &'static [&'static str] {
        match self {
            Self::Tracking => &[
                "current_correction",
                "last_offset",
                "rms_offset",
                "frequency",
                "residual_frequency",
                "skew",
                "root_delay",
                "root_dispersion",
                "last_update_interval",
                "stratum",
            ],
            Self::SourceSample => &[
                "latest_measurement",
                "original_latest_measurement",
                "latest_measurement_error",
                "poll",
                "stratum",
                "reachability",
            ],
            Self::SourceStats => &[
                "estimated_offset",
                "estimated_offset_error",
                "standard_deviation",
                "residual_frequency",
                "skew",
                "samples",
                "runs",
                "span",
            ],
            Self::NtpSample => &[
                "offset",
                "peer_delay",
                "peer_dispersion",
                "response_time",
                "root_delay",
                "root_dispersion",
                "poll",
                "stratum",
            ],
            Self::Selection => &["score", "low_limit", "high_limit"],
            Self::LogTracking => &[
                "frequency",
                "skew",
                "offset",
                "offset_sd",
                "remaining_correction",
                "root_delay",
                "root_dispersion",
                "max_error",
                "stratum",
                "combined_sources",
            ],
            Self::LogMeasurement => &[
                "offset",
                "peer_delay",
                "peer_dispersion",
                "root_delay",
                "root_dispersion",
                "score",
                "local_poll",
                "remote_poll",
                "stratum",
            ],
            Self::LogStatistics => &[
                "estimated_offset",
                "offset_sd",
                "standard_deviation",
                "residual_frequency",
                "skew",
                "stress",
                "samples",
                "runs",
                "asymmetry",
            ],
            Self::RefclockSample => &[
                "cooked_offset",
                "raw_offset",
                "dispersion",
                "pulse",
                "driver_polls",
            ],
            Self::TempcompSample => &["temperature", "compensation"],
            Self::Gnss => &[
                "mode",
                "satellites_used",
                "satellites_seen",
                "gdop",
                "pdop",
                "hdop",
                "vdop",
                "tdop",
            ],
        }
    }

    /// `name` as one of [`Self::columns`].
    pub fn column(self, name: &str) -> Option<Column> {
        self.columns()
            .iter()
            .copied()
            .find(|c| *c == name)
            .map(|name| Column { table: self, name })
    }
}

/// A chartable column of a table, made only by [`Table::column`]: the
/// only text interpolated into SQL here, so it is always one of
/// [`Table::columns`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Column {
    table: Table,
    name: &'static str,
}

impl Column {
    /// Its name.
    pub const fn name(self) -> &'static str {
        self.name
    }

    /// Its table.
    pub const fn table(self) -> Table {
        self.table
    }
}

/// Bucketed readings of several columns of one table over one range.
#[derive(Debug, Clone, PartialEq)]
pub struct Series {
    /// The mean time of each bucket's rows, unix seconds, shared by
    /// every plot: what makes stacked charts line up.
    pub at: Vec<f64>,
    /// One per column asked for, in order.
    pub plots: Vec<Plot>,
    /// The rows read, every bucket's: the count of them in the window,
    /// for nothing more than the bucketing's own pass over them.
    pub rows: i64,
}

/// One column's buckets, against [`Series::at`].  `min` and `max` are
/// kept because a mean alone hides an excursion inside a bucket.  All
/// three are `None` where it has no rows, which is not a gap:
/// [`Plot::gaps`] says where the line breaks, as [`Line::gaps`] does.
#[derive(Debug, Clone, PartialEq)]
pub struct Plot {
    /// The column's table.
    pub table: &'static str,
    /// The column.
    pub column: &'static str,
    /// Each bucket's mean.
    pub mean: Vec<Option<f64>>,
    /// Each bucket's lowest.
    pub min: Vec<Option<f64>>,
    /// Each bucket's highest.
    pub max: Vec<Option<f64>>,
    /// Indexes into [`Series::at`] where the line breaks.
    pub gaps: Vec<usize>,
}

/// One column of every source, bucketed on one grid.
#[derive(Debug, Clone, PartialEq)]
pub struct Overlay {
    /// The bucket centers, unix seconds, shared by every line.
    pub at: Vec<f64>,
    /// One per source with rows in the range.
    pub lines: Vec<Line>,
}

/// One source's buckets, against [`Overlay::at`]; `None` where it has
/// none.  A source's samples fall in few of the grid's buckets when the
/// others are sampled more often, so `None` is not a gap: [`Line::gaps`]
/// says where the line breaks.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    /// The source's ID.
    pub source_id: i64,
    /// Each bucket's mean.
    pub mean: Vec<Option<f64>>,
    /// Indexes into [`Overlay::at`] where the line breaks.
    pub gaps: Vec<usize>,
}

/// A time range and how finely to bucket it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    /// Unix seconds, inclusive.
    pub from: f64,
    /// Unix seconds, inclusive.
    pub to: f64,
    /// At most this many buckets.
    pub points: usize,
}

impl Window {
    fn stored(self) -> (i64, i64, i64) {
        // Rounded to whole nanoseconds, and kept to the years an i64 of
        // them holds: a request for "until the year 2286" would
        // otherwise overflow the bucket arithmetic.
        let ns = |s: f64| (s.clamp(0.0, LATEST) * NANOSECONDS).round() as i64;
        let points = i64::try_from(self.points.clamp(MIN_POINTS, MAX_POINTS)).unwrap_or(1);
        (ns(self.from), ns(self.to).max(ns(self.from)), points)
    }
}

/// A row's numeric columns, by name.
pub type Values = Vec<(&'static str, f64)>;

/// What a tempcomp fit reads, row by row, each of a range's rows or
/// every so many of them.
#[derive(Debug, Clone, PartialEq)]
pub struct TempcompReadings {
    /// tempcomp.log's, oldest first.
    pub temperature: Every<TempcompReading>,
    /// chronyd's clock updates, oldest first.
    pub updates: Every<ClockUpdate>,
}

/// Rows, every `stride`th of a range's: 1 for all of them.
#[derive(Debug, Clone, PartialEq)]
pub struct Every<T> {
    pub rows: Vec<T>,
    pub stride: usize,
}

/// A line of tempcomp.log.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TempcompReading {
    /// Unix seconds.
    pub at: f64,
    /// As the sensor reads, in its own units.
    pub temperature: f64,
    /// The compensation chronyd applied from it, ppm.
    pub compensation: f64,
}

/// A clock update of chronyd's.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClockUpdate {
    /// Its time, unix seconds.
    pub at: f64,
    /// The clock's own frequency, ppm: chronyd's, the compensation in
    /// force when it was read out taken out by its exact inverse,
    /// F (1 - C 1e-6) - C (`LCL_ReadAbsoluteFrequency`, chrony 4.6
    /// `local.c`).
    pub frequency: f64,
    /// Whether a PPS steered it: its reference a refclock whose latest
    /// raw sample then was a pulse.
    pub pps: bool,
}

/// How many of `rows` rows to take one of, to keep to about `limit`.
fn stride(rows: usize, limit: usize) -> usize {
    rows.div_ceil(limit.max(1)).max(1)
}

/// A second, in unix nanoseconds: a log line's time's resolution.
const SECOND: i64 = 1_000_000_000;

/// How long before a clock update a PPS's latest raw sample may be and
/// still say whether it was steering: well past the driver's poll, well
/// short of the refclock's going unreachable unnoticed.
const PPS_FRESH: i64 = 600 * SECOND;

/// A clock update as a table holds it, before the compensation in its
/// frequency is known.
struct Update {
    /// Its time, unix nanoseconds: the protocol's reference time, or the
    /// log line's second.
    at: i64,
    /// When the update was made, unix nanoseconds, from and before:
    /// chronyd's frequency changes only then, whatever compensation
    /// follows (`LCL_SetTempComp` keeps `LCL_ReadAbsoluteFrequency`'s
    /// value, chrony 4.6 `local.c`), so the compensation in it is the
    /// one in force then.  Logged, the line's second; read by the
    /// protocol, to the poll that saw it, from the poll before, where
    /// the daemon was polling then, else from its reference time,
    /// fuzzed up to a second earlier (`fuzz_ref_time`, `reference.c`).
    made: (i64, i64),
    /// chronyd's frequency, ppm, compensation and all.
    frequency: f64,
    /// Its reference's name, if a refclock, not an NTP server.
    refclock: Option<String>,
}

/// When each refclock's raw samples say a PPS was steering the clock:
/// its latest sample with a pulse field, at or before a time and no
/// more than `PPS_FRESH` before it, was a pulse.  Asked of the index
/// a few times, not read sample by sample: the answer holds until the
/// pulse goes stale or another kind of sample comes.
struct Pulses {
    /// Whether there are raw samples at all.
    sampled: bool,
    /// Each refclock's latest answer: from and before when, unix
    /// nanoseconds, and whether a pulse was steering.
    known: HashMap<String, (i64, i64, bool)>,
}

impl Pulses {
    fn new(sampled: bool) -> Self {
        Self {
            sampled,
            known: HashMap::new(),
        }
    }

    /// Whether a PPS was steering `reference` at `at`, unix nanoseconds.
    fn pulsed(&mut self, reader: &Reader, reference: &str, at: i64) -> Result<bool> {
        if !self.sampled {
            return Ok(false);
        }
        if let Some((from, before, pulsed)) = self.known.get(reference)
            && (*from..*before).contains(&at)
        {
            return Ok(*pulsed);
        }
        let known = reader.pulse_at(reference, at)?;
        self.known.insert(reference.to_owned(), known);
        Ok(known.2)
    }
}

/// tempcomp.log's readings, walked in order to find the compensation in
/// force at times that only go forward; each `stride`th kept.
struct Compensations {
    stride: usize,
    /// How many have been read.
    read: usize,
    /// Those kept.
    kept: Vec<TempcompReading>,
    /// The last reading's compensation known to be before the time last
    /// asked of, if any.
    before: Option<f64>,
    /// Readings that may or may not be before it, oldest first: unix
    /// nanoseconds, compensation.
    unsure: VecDeque<(i64, f64)>,
}

impl Compensations {
    fn new(stride: usize) -> Self {
        Self {
            stride,
            read: 0,
            kept: Vec::new(),
            before: None,
            unsure: VecDeque::new(),
        }
    }

    fn take(&mut self, (at, temperature, compensation): (i64, f64, f64)) {
        if self.read.is_multiple_of(self.stride) {
            self.kept.push(TempcompReading {
                at: at as f64 / NANOSECONDS,
                temperature,
                compensation,
            });
        }
        self.read += 1;
    }

    /// A reading from before the range, not kept: the one in force at
    /// its start.
    fn seed(&mut self, at: i64, compensation: f64) {
        self.unsure.push_back((at, compensation));
    }

    /// The readings known to be before `from`, each in the second its
    /// line says, taken as in force.
    fn settle(&mut self, from: i64) {
        while let Some(&(at, compensation)) = self.unsure.front() {
            if at + SECOND > from {
                break;
            }
            self.before = Some(compensation);
            self.unsure.pop_front();
        }
    }

    /// The compensation in force throughout `(from, before)`, unix
    /// nanoseconds, from readings `next` gives: None where none was, or
    /// where it may have changed in it, so which is not known.  `from`
    /// only goes forward from one asked to the next.
    fn in_force(
        &mut self,
        next: &mut impl FnMut() -> Result<Option<(i64, f64, f64)>>,
        (from, before): (i64, i64),
    ) -> Result<Option<f64>> {
        self.settle(from);
        // Read on to the first reading at or past `before`, held for a
        // later one.
        while self.unsure.back().is_none_or(|(at, _)| *at < before) {
            let Some(reading) = next()? else { break };
            self.take(reading);
            self.unsure.push_back((reading.0, reading.2));
            self.settle(from);
        }
        // The last that may be before `before`.
        let latest = self
            .unsure
            .iter()
            .rev()
            .find(|(at, _)| *at < before)
            .map(|(_, c)| *c)
            .or(self.before);
        Ok(self.before.filter(|before| Some(*before) == latest))
    }

    /// The rest of the readings, to keep.
    fn drain(&mut self, next: &mut impl FnMut() -> Result<Option<(i64, f64, f64)>>) -> Result<()> {
        while let Some(reading) = next()? {
            self.take(reading);
        }
        Ok(())
    }
}

/// The `status` row: the daemon's last poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// When the daemon last polled, unix nanoseconds.
    pub polled_at: i64,
    /// `up`, `down` or `unsupported`.
    pub state: String,
    /// Why, when not up.
    pub detail: Option<String>,
    /// chronyd's PID, when running.
    pub chronyd_pid: Option<i64>,
}

/// chronyd's latest `tracking` report, by name, as the strip shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Tracking {
    /// When the clock was last updated, unix nanoseconds; 0 while
    /// unsynchronized.
    pub reference_time: i64,
    /// The reference ID.
    pub reference_id: i64,
    /// The reference's address.
    pub reference_address: String,
    /// The local stratum.
    pub stratum: i64,
    /// The leap status.
    pub leap: String,
    /// The other columns, by name, in [`Table::Tracking`]'s order.
    pub values: Values,
}

impl Tracking {
    /// Whether chronyd is serving its local reference.
    pub fn local(&self) -> bool {
        self.reference_id == i64::from(ReferenceId::LOCAL.0)
    }
}

/// One source, with the latest of each report about it.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    /// Its ID.
    pub id: i64,
    /// Its address: IP, or a refclock's reference ID in hex.
    pub address: String,
    /// `client`, `peer` or `refclock`.
    pub mode: String,
    /// Its configured name.
    pub name: Option<String>,
    /// Unix nanoseconds.
    pub first_seen: i64,
    /// Unix nanoseconds.
    pub last_seen: i64,
    /// Whether chronyd no longer has it: it was not in the daemon's
    /// latest read of the sources, or its last event is its removal.
    pub removed: bool,
    /// chronyd's latest `sources` report of it: state, and the columns
    /// by name, without the sample's while it has none.  From its
    /// latest sample in a database older than [`SOURCE_REPORT`](crate::schema::SOURCE_REPORT).
    pub report: Option<(String, Values)>,
    /// Its latest selection: state character, and the columns by name.
    pub selection: Option<(String, Values)>,
    /// Its latest regression, by name.
    pub stats: Option<Values>,
    /// Its latest NTP packet, by name.
    pub ntp: Option<Values>,
}

/// A source a log names, and what the table holds of it.
#[derive(Debug, Clone, PartialEq)]
pub struct Named {
    /// Its address, or a refclock's reference.
    pub name: String,
    /// Its first and last rows' times, unix seconds.
    pub first: f64,
    /// See `first`.
    pub last: f64,
}

/// One event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// Unix nanoseconds.
    pub at: i64,
    /// Its kind's name (`EventKind::name`).
    pub kind: String,
    /// The source it is about, if one.
    pub source_id: Option<i64>,
    /// What else is known.
    pub detail: Option<String>,
}

/// One row of `server_stats`: chronyd's counters as a server, since
/// it started, as of `at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerCounts {
    /// Unix nanoseconds.
    pub at: i64,
    pub ntp_received: i64,
    pub ntp_dropped: i64,
    pub ntp_authenticated: i64,
    pub ntp_interleaved: i64,
    pub nts_ke_accepted: i64,
    /// `None` before chrony 4.4.
    pub responses_sent: Option<i64>,
}

/// One NTP source's count of requests sent to it, as of a packet from
/// it (`ntp_sample`'s `total_transmitted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transmitted {
    pub source_id: i64,
    /// Unix nanoseconds.
    pub at: i64,
    pub total: i64,
}

/// One row of `host_health`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostHealthRow {
    /// Unix nanoseconds.
    pub at: i64,
    /// Degrees Celsius.
    pub cpu_temperature: Option<f64>,
    /// Load averages over 1, 5 and 15 minutes.
    pub load: [f64; 3],
    /// Bytes.
    pub memory_total: Option<i64>,
    pub memory_available: Option<i64>,
    /// Bytes since boot, every interface but loopback.
    pub rx_bytes: i64,
    pub tx_bytes: i64,
}

/// One row of `client_counts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientCountsRow {
    /// Unix nanoseconds.
    pub at: i64,
    pub clients: i64,
    pub ipv4: i64,
    pub ipv6: i64,
    /// Clients whose last request was within `window` seconds.
    pub active: i64,
    pub window: i64,
    /// Of `clients` and of `active`, those on the LAN; `None` before
    /// schema 13.
    pub local: Option<i64>,
    pub local_active: Option<i64>,
}

/// One row of `client_top`, by rank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopClientRow {
    /// Unix nanoseconds, when counted.
    pub at: i64,
    pub address: String,
    pub ntp_hits: i64,
    pub ntp_drops: i64,
    /// Log2 seconds between requests.
    pub interval: Option<i64>,
    /// Seconds since its last request, as of `at`.
    pub last_ago: Option<i64>,
    /// Whether it is on the LAN.
    pub local: bool,
}

/// One cell of the sky, as [`Reader::sky_mask`] gives it.
#[derive(Debug, Clone, PartialEq)]
pub struct SkyCell {
    /// The cell's lowest azimuth and elevation, degrees.
    pub azimuth: f64,
    pub elevation: f64,
    /// The mean signal of the readings that heard one, dB-Hz.
    pub snr_mean: Option<f64>,
    /// Readings in the cell, and of them those with no signal.
    pub readings: i64,
    pub unheard: i64,
}

/// One read of an appliance's status, as [`Reader::appliances`] gives
/// it; the fields as `appliance` holds them.
#[derive(Debug, Clone, PartialEq)]
pub struct ApplianceRow {
    /// Stored nanoseconds.
    pub at: i64,
    pub name: String,
    pub error: Option<String>,
    pub model: Option<String>,
    pub version: Option<String>,
    pub uptime: Option<i64>,
    pub status: Option<String>,
    pub stratum: Option<i64>,
    pub leap: Option<String>,
    pub clock_jitter: Option<f64>,
    pub system_jitter: Option<f64>,
    pub pll_frequency: Option<f64>,
    pub rx_rate: Option<f64>,
    pub tx_rate: Option<f64>,
    pub clients: Option<i64>,
    pub gnss_mode: Option<String>,
    pub sats_seen: Option<i64>,
    pub sats_used: Option<i64>,
    pub snr_mean: Option<f64>,
    pub temperature: Option<f64>,
    pub power: Option<f64>,
    pub cpu: Option<f64>,
    pub memory_used: Option<f64>,
    pub memory_total: Option<f64>,
    pub board_temperature: Option<f64>,
    pub oscillator_temperature: Option<f64>,
    pub discipline: Option<f64>,
    pub pps_gps_stddev: Option<f64>,
    pub pps_in_offset: Option<f64>,
    pub pps_out_offset: Option<f64>,
    pub pps_hold_offset: Option<f64>,
    pub pps_gps_frequency: Option<f64>,
    pub pps_out_frequency: Option<f64>,
    pub ptp_state: Option<String>,
    pub power_status: Option<String>,
    pub clients_v4: Option<i64>,
    pub clients_v6: Option<i64>,
}

/// `appliance`'s columns, in [`appliance_row`]'s order.
const APPLIANCE_COLUMNS: &str = "at, name, error, model, version, uptime, status, stratum, leap,
    clock_jitter, system_jitter, pll_frequency, rx_rate, tx_rate, clients, gnss_mode, sats_seen,
    sats_used, snr_mean, temperature, power, cpu, memory_used, memory_total, board_temperature,
    oscillator_temperature, discipline, pps_gps_stddev, pps_in_offset, pps_out_offset,
    pps_hold_offset, pps_gps_frequency, pps_out_frequency, ptp_state, power_status, clients_v4,
    clients_v6";

fn appliance_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApplianceRow> {
    Ok(ApplianceRow {
        at: row.get(0)?,
        name: row.get(1)?,
        error: row.get(2)?,
        model: row.get(3)?,
        version: row.get(4)?,
        uptime: row.get(5)?,
        status: row.get(6)?,
        stratum: row.get(7)?,
        leap: row.get(8)?,
        clock_jitter: row.get(9)?,
        system_jitter: row.get(10)?,
        pll_frequency: row.get(11)?,
        rx_rate: row.get(12)?,
        tx_rate: row.get(13)?,
        clients: row.get(14)?,
        gnss_mode: row.get(15)?,
        sats_seen: row.get(16)?,
        sats_used: row.get(17)?,
        snr_mean: row.get(18)?,
        temperature: row.get(19)?,
        power: row.get(20)?,
        cpu: row.get(21)?,
        memory_used: row.get(22)?,
        memory_total: row.get(23)?,
        board_temperature: row.get(24)?,
        oscillator_temperature: row.get(25)?,
        discipline: row.get(26)?,
        pps_gps_stddev: row.get(27)?,
        pps_in_offset: row.get(28)?,
        pps_out_offset: row.get(29)?,
        pps_hold_offset: row.get(30)?,
        pps_gps_frequency: row.get(31)?,
        pps_out_frequency: row.get(32)?,
        ptp_state: row.get(33)?,
        power_status: row.get(34)?,
        clients_v4: row.get(35)?,
        clients_v6: row.get(36)?,
    })
}

/// One of a watched appliance's NTP sources at one read, from
/// `appliance_source`.
#[derive(Debug, Clone, PartialEq)]
pub struct ApplianceSourceRow {
    /// Stored nanoseconds.
    pub at: i64,
    pub name: String,
    pub tally: String,
    pub remote: String,
    pub refid: String,
    pub stratum: Option<i64>,
    pub kind: Option<String>,
    pub since: Option<i64>,
    pub poll: Option<i64>,
    pub reach: Option<i64>,
    pub delay: Option<f64>,
    pub offset: Option<f64>,
    pub jitter: Option<f64>,
}

fn appliance_source_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApplianceSourceRow> {
    Ok(ApplianceSourceRow {
        at: row.get(0)?,
        name: row.get(1)?,
        tally: row.get(2)?,
        remote: row.get(3)?,
        refid: row.get(4)?,
        stratum: row.get(5)?,
        kind: row.get(6)?,
        since: row.get(7)?,
        poll: row.get(8)?,
        reach: row.get(9)?,
        delay: row.get(10)?,
        offset: row.get(11)?,
        jitter: row.get(12)?,
    })
}

/// `appliance_source`'s columns, in [`appliance_source_row`]'s order.
const APPLIANCE_SOURCE_COLUMNS: &str =
    "at, name, tally, remote, refid, stratum, type, since, poll, reach, delay, offset, jitter";

/// chronyd's clients from one country, as last counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientCountryRow {
    /// ISO 3166-1 alpha-2.
    pub country: String,
    /// When counted, stored nanoseconds.
    pub at: i64,
    pub clients: i64,
    pub active: i64,
}

/// One satellite at one time, from `gnss_satellite`.
#[derive(Debug, Clone, PartialEq)]
pub struct SatelliteRow {
    /// Unix nanoseconds.
    pub at: i64,
    pub device: String,
    pub constellation: String,
    pub svid: i64,
    /// Degrees.
    pub azimuth: Option<f64>,
    pub elevation: Option<f64>,
    /// dB-Hz.
    pub snr: Option<f64>,
    pub used: bool,
}

/// One of the NTP Pool's monitors, from `pool_monitor`.
#[derive(Debug, Clone, PartialEq)]
pub struct PoolMonitorRow {
    /// The address the pool knows the server by.
    pub address: String,
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub status: String,
    pub score: Option<f64>,
    /// ms.
    pub avg_rtt: Option<f64>,
    /// Unix nanoseconds.
    pub at: Option<i64>,
    /// Seconds.
    pub offset: Option<f64>,
    /// ms.
    pub rtt: Option<f64>,
}

/// What chronyd's clock was synchronized to at one update, from
/// `tracking`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncState {
    /// Unix nanoseconds.
    pub at: i64,
    pub stratum: i64,
    /// Whether chronyd was synchronized: a reference time, and a leap
    /// status other than unsynchronized.
    pub synchronized: bool,
}

/// The database file as SQLite reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DatabaseSize {
    /// Bytes in use and free, of the main file.
    pub bytes: i64,
    pub free_bytes: i64,
    /// The oldest measurement, unix nanoseconds: `tracking`'s first row.
    pub oldest: Option<i64>,
}

/// A receiver's latest fix and satellites, from `gnss`.
#[derive(Debug, Clone, PartialEq)]
pub struct GnssLatest {
    pub device: String,
    /// Unix nanoseconds.
    pub at: i64,
    /// TPV's mode: 0 unknown, 1 no fix, 2 2D, 3 3D.
    pub mode: i64,
    /// TPV's status: 7 a surveyed-in position.
    pub status: Option<i64>,
    pub satellites_used: Option<i64>,
    pub satellites_seen: Option<i64>,
    pub pdop: Option<f64>,
    pub tdop: Option<f64>,
}

/// One constellation of a receiver's satellites, from
/// `gnss_constellation`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConstellationRow {
    pub device: String,
    /// Unix nanoseconds.
    pub at: i64,
    pub name: String,
    pub seen: i64,
    pub used: i64,
    /// dB-Hz.
    pub snr_mean: Option<f64>,
    pub snr_used_mean: Option<f64>,
}

/// A receiver's satellites at one time, every constellation together.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SkyPoint {
    /// Unix nanoseconds.
    pub at: i64,
    pub seen: i64,
    pub used: i64,
    /// The mean signal-to-noise ratio of the satellites used, dB-Hz,
    /// each constellation's weighted by its satellites.
    pub snr_used_mean: Option<f64>,
}

/// One row of `pool_score`.
#[derive(Debug, Clone, PartialEq)]
pub struct PoolScoreRow {
    /// The address the pool knows the server by.
    pub address: String,
    /// Unix nanoseconds, the pool's time.
    pub at: i64,
    pub score: f64,
    pub step: f64,
    /// Seconds.
    pub offset: Option<f64>,
}

const HOST_HEALTH: &str = "at, cpu_temperature, load1, load5, load15, memory_total,
    memory_available, rx_bytes, tx_bytes";

fn host_health_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HostHealthRow> {
    Ok(HostHealthRow {
        at: row.get(0)?,
        cpu_temperature: row.get(1)?,
        load: [row.get(2)?, row.get(3)?, row.get(4)?],
        memory_total: row.get(5)?,
        memory_available: row.get(6)?,
        rx_bytes: row.get(7)?,
        tx_bytes: row.get(8)?,
    })
}

const CLIENT_COUNTS: &str = "at, clients, ipv4, ipv6, active, window, local, local_active";

fn client_counts_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClientCountsRow> {
    Ok(ClientCountsRow {
        at: row.get(0)?,
        clients: row.get(1)?,
        ipv4: row.get(2)?,
        ipv6: row.get(3)?,
        active: row.get(4)?,
        window: row.get(5)?,
        local: row.get(6)?,
        local_active: row.get(7)?,
    })
}

const POOL_SCORE: &str = "at, score, step, offset, address";

fn pool_score_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PoolScoreRow> {
    Ok(PoolScoreRow {
        at: row.get(0)?,
        score: row.get(1)?,
        step: row.get(2)?,
        offset: row.get(3)?,
        address: row.get(4)?,
    })
}

/// `server_stats`' columns, as [`ServerCounts`] reads them.
const SERVER_COUNTS: &str = "at, ntp_received, ntp_dropped, ntp_authenticated, ntp_interleaved,
    nts_ke_accepted, responses_sent";

fn server_counts(row: &rusqlite::Row<'_>) -> rusqlite::Result<ServerCounts> {
    Ok(ServerCounts {
        at: row.get(0)?,
        ntp_received: row.get(1)?,
        ntp_dropped: row.get(2)?,
        ntp_authenticated: row.get(3)?,
        ntp_interleaved: row.get(4)?,
        nts_ke_accepted: row.get(5)?,
        responses_sent: row.get(6)?,
    })
}

/// How many times [`Reader::read`] reads a database that a checkpoint
/// changes under it before giving up.
const ATTEMPTS: usize = 3;

/// A file as the filesystem describes it: what a write changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fingerprint {
    inode: u64,
    length: u64,
    /// Modification time: seconds, then nanoseconds.
    modified: (i64, i64),
}

impl Fingerprint {
    fn of(path: &Path) -> Result<Self> {
        let metadata = std::fs::metadata(path)?;
        Ok(Self {
            inode: metadata.ino(),
            length: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        })
    }
}

/// The database, open for reading.
#[derive(Debug)]
pub struct Reader {
    connection: Connection,
    path: PathBuf,
    /// When opened `immutable`, the file as it was just before: what
    /// it must still be for what was read to be right.
    immutable: Option<Fingerprint>,
}

impl Reader {
    /// `f` of the database at `path`, which must exist, with a
    /// connection of its own: read again, with another, when the file
    /// changed under an `immutable` one (see the module's
    /// documentation), its result or error then not to be trusted.
    pub fn read<T, E: From<Error>>(
        path: &Path,
        f: impl Fn(&Self) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        for _ in 0..ATTEMPTS {
            let reader = Self::open(path)?;
            let result = f(&reader);
            if reader.unchanged()? {
                return result;
            }
        }
        Err(Error::Changing {
            path: path.to_owned(),
            attempts: ATTEMPTS,
        }
        .into())
    }

    /// Whether the file is as it was when opened, if `immutable`.
    fn unchanged(&self) -> Result<bool> {
        Ok(match self.immutable {
            Some(before) => Fingerprint::of(&self.path)? == before,
            None => true,
        })
    }

    /// Open the database at `path`, which must exist.
    fn open(path: &Path) -> Result<Self> {
        // Before looking for the WAL: a checkpoint after is then seen.
        let before = Fingerprint::of(path)?;
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        let writing = Path::new(&wal).exists();
        let uri = format!(
            "file:{}?mode=ro{}",
            uri_path(path),
            if writing { "" } else { "&immutable=1" }
        );
        let connection = Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|source| Error::Open {
            path: path.to_owned(),
            source,
        })?;
        Ok(Self {
            connection,
            path: path.to_owned(),
            immutable: (!writing).then_some(before),
        })
    }

    /// Whether the database has `table`: one from before its schema
    /// added the table reads as empty, not as an error, so the web view
    /// shows what an older database holds until the daemon migrates it.
    fn exists(&self, table: Table) -> Result<bool> {
        self.has_table(table.name())
    }

    /// Whether the database has the table `name`, chartable or not.
    fn has_table(&self, name: &str) -> Result<bool> {
        Ok(self
            .connection
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![name],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// The fact stored under `key`, if any.
    fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .connection
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// The daemon's last poll, if it has polled.
    pub fn status(&self) -> Result<Option<Status>> {
        Ok(self
            .connection
            .query_row(
                "SELECT polled_at, state, detail, chronyd_pid FROM status WHERE id = 1",
                [],
                |row| {
                    Ok(Status {
                        polled_at: row.get(0)?,
                        state: row.get(1)?,
                        detail: row.get(2)?,
                        chronyd_pid: row.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    /// chronyd's refclocks locked to others, as the daemon last read its
    /// configuration; none before a daemon did.  A line not understood
    /// is left out.
    pub fn refclock_locks(&self) -> Result<Vec<RefclockLock>> {
        let stored = self.meta(REFCLOCK_LOCKS)?;
        Ok(stored
            .unwrap_or_default()
            .lines()
            .filter_map(RefclockLock::parse)
            .collect())
    }

    /// What a tempcomp fit needs from `from` to `to`, unix seconds, row by
    /// row, not bucketed: a bucket's mean temperature is not a reading,
    /// and a temperature and a frequency in one bucket can be most of it
    /// apart.  The temperatures kept to about `temperatures` rows and the
    /// updates to about `updates`, by taking every so many; each update's
    /// compensation found from all the readings, kept or not, and the
    /// rows read one at a time, not held.
    pub fn tempcomp_readings(
        &self,
        from: f64,
        to: f64,
        temperatures: usize,
        updates: usize,
    ) -> Result<TempcompReadings> {
        let (from, to, _) = Window {
            from,
            to,
            points: MIN_POINTS,
        }
        .stored();
        // One snapshot: rows written between the counts and the reads
        // would push past the limits.
        let _snapshot = self.connection.unchecked_transaction()?;
        let sampled = self.exists(Table::TempcompSample)?;
        let readings = if sampled {
            self.connection.query_row(
                "SELECT COUNT(*) FROM tempcomp_sample WHERE at >= ?1 AND at <= ?2",
                params![from, to],
                |row| row.get::<_, i64>(0),
            )? as usize
        } else {
            0
        };
        let found = self.clock_updates(from, to)?;
        let (temperature_stride, update_stride) =
            (stride(readings, temperatures), stride(found.len(), updates));
        let mut cursor = Compensations::new(temperature_stride);
        // The reading in force at the range's start.
        if sampled
            && let Some((at, compensation)) = self
                .connection
                .query_row(
                    "SELECT at, compensation FROM tempcomp_sample WHERE at < ?1
                     ORDER BY at DESC LIMIT 1",
                    params![from],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
        {
            cursor.seed(at, compensation);
        }
        let mut statement = self.connection.prepare(
            "SELECT at, temperature, compensation FROM tempcomp_sample
             WHERE at >= ?1 AND at <= ?2 ORDER BY at",
        )?;
        let mut rows = if readings > 0 {
            Some(statement.query(params![from, to])?)
        } else {
            None
        };
        let mut next = || -> Result<Option<(i64, f64, f64)>> {
            match rows.as_mut() {
                Some(rows) => Ok(rows
                    .next()?
                    .map(|row| Ok::<_, rusqlite::Error>((row.get(0)?, row.get(1)?, row.get(2)?)))
                    .transpose()?),
                None => Ok(None),
            }
        };
        let mut pulses = Pulses::new(self.exists(Table::RefclockSample)?);
        let mut kept = Vec::new();
        for (index, update) in found.iter().enumerate() {
            let compensation = cursor.in_force(&mut next, update.made)?;
            if index % update_stride != 0 {
                continue;
            }
            let Some(compensation) = compensation else {
                continue;
            };
            let pps = match &update.refclock {
                Some(reference) => pulses.pulsed(self, reference, update.at)?,
                None => false,
            };
            kept.push(ClockUpdate {
                at: update.at as f64 / NANOSECONDS,
                frequency: update.frequency * (1.0 - compensation * 1e-6) - compensation,
                pps,
            });
        }
        cursor.drain(&mut next)?;
        Ok(TempcompReadings {
            temperature: Every {
                rows: cursor.kept,
                stride: temperature_stride,
            },
            updates: Every {
                rows: kept,
                stride: update_stride,
            },
        })
    }

    /// chronyd's clock updates from `from` to `to`, unix nanoseconds, in
    /// the order they were made.  tracking.log's first, its
    /// line written as the update was made, and every one; the
    /// protocol's only where the log has none for it, as where chronyd
    /// does not log tracking or the log is not yet read: those the
    /// daemon read, and only the latest at each read.  Neither chronyd's
    /// local reference, which the protocol reports at every read, nor
    /// the log's line of chronyd losing its reference, stratum 0
    /// (`REF_SetUnsynchronised`), is an update.
    fn clock_updates(&self, from: i64, to: i64) -> Result<Vec<Update>> {
        let logged = self.exists(Table::LogTracking)?;
        let recording = self.recording()?;
        let intervals = self.poll_intervals()?;
        // The poll before `polled`, unix nanoseconds, no later than it
        // was, if the daemon was polling then: a poll late by up to its
        // interval taken in.
        let poll_before = |polled: i64| {
            let (started, seconds) = intervals
                .iter()
                .rev()
                .find(|(started, _)| *started <= polled)?;
            let before = polled - (2.0 * seconds * NANOSECONDS) as i64;
            (*started <= before && recording.contains(before as f64)).then_some(before)
        };
        // The log's lines, from a little before the range: those before
        // it only to say which of the protocol's rows the log has.
        let mut logged_lines = Vec::new();
        if logged {
            let mut statement = self.connection.prepare(
                "SELECT at, frequency, reference FROM log_tracking
                 WHERE at >= ?1 AND at <= ?2 AND stratum > 0 ORDER BY at",
            )?;
            let mut rows = statement.query(params![from - 2 * SECOND, to])?;
            while let Some(row) = rows.next()? {
                let at: i64 = row.get(0)?;
                let reference: String = row.get(2)?;
                logged_lines.push(Update {
                    at,
                    made: (at, at + SECOND),
                    frequency: row.get(1)?,
                    refclock: reference.parse::<IpAddr>().is_err().then_some(reference),
                });
            }
        }
        // The first line not yet passed, walked alongside the protocol's
        // rows to find which the log has.
        let mut probed = 0;
        let mut log_has = |(made, polled): (i64, i64)| {
            // A line whose second meets the time the update was made in.
            while logged_lines
                .get(probed)
                .is_some_and(|line| line.at + SECOND <= made)
            {
                probed += 1;
            }
            logged_lines
                .get(probed)
                .is_some_and(|line| line.at < polled)
        };
        let mut protocol = Vec::new();
        if self.exists(Table::Tracking)? {
            let mut statement = self.connection.prepare(
                "SELECT reference_time, at, frequency, reference_id, reference_address,
                     last_offset, rms_offset FROM tracking
                 WHERE reference_time >= ?1 AND reference_time <= ?2 AND reference_id != ?3
                 ORDER BY reference_time",
            )?;
            let mut rows = statement.query(params![from, to, ReferenceId::LOCAL.0])?;
            // The last row's (reference ID, last offset, RMS offset): rows
            // written before schema 5 repeat an update at every slew.
            let mut last: Option<(u32, f64, f64)> = None;
            while let Some(row) = rows.next()? {
                let at: i64 = row.get(0)?;
                let polled: i64 = row.get(1)?;
                let reference_id: u32 = row.get(3)?;
                let same = Some((reference_id, row.get(5)?, row.get(6)?));
                if std::mem::replace(&mut last, same) == same {
                    continue;
                }
                let made = (
                    poll_before(polled).map_or(at - SECOND, |before| before.max(at - SECOND)),
                    polled + 1,
                );
                if log_has(made) {
                    continue;
                }
                let address: String = row.get(4)?;
                protocol.push(Update {
                    at,
                    made,
                    frequency: row.get(2)?,
                    refclock: if address.parse::<IpAddr>().is_ok() {
                        None
                    } else {
                        ReferenceId(reference_id).text()
                    },
                });
            }
        }
        let first = logged_lines.partition_point(|line| line.at < from);
        let mut log = logged_lines.into_iter().skip(first).peekable();
        let mut protocol = protocol.into_iter().peekable();
        let mut updates = Vec::new();
        loop {
            let protocol_first = match (protocol.peek(), log.peek()) {
                (Some(p), Some(l)) => p.made.0 <= l.made.0,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            updates.extend(if protocol_first {
                protocol.next()
            } else {
                log.next()
            });
        }
        Ok(updates)
    }

    /// When chronyd started, unix nanoseconds, oldest first, from `from`
    /// to `to`, unix seconds: restarted, or the host booted, as the
    /// daemon saw it.  Where its PID file is read, a new chronyd is a
    /// new PID, `chronyd_restart`; coming back up is then only chronyd
    /// answering again, a busy host's missed polls, the same process.
    /// Only where the PID is unknown is coming back up taken as a start.
    pub fn chronyd_starts(&self, from: f64, to: f64) -> Result<Vec<i64>> {
        let (from, to, _) = Window {
            from,
            to,
            points: MIN_POINTS,
        }
        .stored();
        let known: bool = self.connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM status WHERE chronyd_pid IS NOT NULL)",
            [],
            |row| row.get(0),
        )?;
        let kinds = [
            EventKind::ChronydRestart,
            EventKind::Boot,
            EventKind::ChronydUp,
        ];
        let counted = if known { &kinds[..2] } else { &kinds[..] };
        let names: Vec<String> = counted.iter().map(|k| format!("'{}'", k.name())).collect();
        let mut statement = self.connection.prepare(&format!(
            "SELECT at FROM event WHERE kind IN ({}) AND at >= ?1 AND at <= ?2 ORDER BY at",
            names.join(", ")
        ))?;
        let rows = statement.query_map(params![from, to], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Each run of the daemon's start and poll interval, unix
    /// nanoseconds and seconds, oldest first: none where its database
    /// is older than the table.
    fn poll_intervals(&self) -> Result<Vec<(i64, f64)>> {
        if !self.has_table("poll_interval")? {
            return Ok(Vec::new());
        }
        let mut statement = self
            .connection
            .prepare("SELECT at, seconds FROM poll_interval ORDER BY at")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether `reference`'s raw samples say a PPS was steering the clock
    /// at `at`, unix nanoseconds, as [`Pulses`] has it, and from and
    /// before when that holds.
    fn pulse_at(&self, reference: &str, at: i64) -> Result<(i64, i64, bool)> {
        // The first sample after `after`, by no more than `PPS_FRESH`,
        // that was a pulse, or not: bounded, so that without the index
        // each lookup reads few samples.
        let first_after = |pulse: bool, after: i64| -> Result<Option<i64>> {
            Ok(self
                .connection
                .prepare_cached(
                    "SELECT MIN(at) FROM refclock_sample
                     WHERE reference = ?1 AND pulse = ?2 AND at > ?3 AND at <= ?4",
                )?
                .query_row(params![reference, pulse, after, after + PPS_FRESH], |row| {
                    row.get(0)
                })?)
        };
        let pulse: Option<i64> = self
            .connection
            .prepare_cached(
                "SELECT MAX(at) FROM refclock_sample
                 WHERE reference = ?1 AND pulse = 1 AND at <= ?2 AND at >= ?3",
            )?
            .query_row(params![reference, at, at - PPS_FRESH], |row| row.get(0))?;
        if let Some(pulse) = pulse {
            // Until it goes stale, or the next sample that is not one.
            let none = first_after(false, pulse)?;
            if none.is_none_or(|none| none > at) {
                let stale = pulse + PPS_FRESH + 1;
                return Ok((at, none.map_or(stale, |none| none.min(stale)), true));
            }
        }
        // Until the next pulse, or as long again.
        let next = first_after(true, at)?;
        Ok((at, next.unwrap_or(at + PPS_FRESH + 1), false))
    }

    /// Why the daemon's last read of chronyd's configuration failed, if
    /// it did.
    pub fn chrony_config_error(&self) -> Result<Option<String>> {
        let stored = self.meta(CHRONY_CONFIG_ERROR)?;
        Ok(stored.filter(|error| !error.is_empty()))
    }

    /// chronyd's `tempcomp` sensor, as the daemon last read its
    /// configuration, if it has one.
    pub fn tempcomp(&self) -> Result<Option<Tempcomp>> {
        let stored = self.meta(TEMPCOMP)?;
        Ok(stored.as_deref().and_then(Tempcomp::parse))
    }

    /// The poll interval of the daemon's latest run, seconds: none
    /// before a daemon ran, or where its database is older than the
    /// table.
    pub fn poll_interval(&self) -> Result<Option<f64>> {
        if !self.has_table("poll_interval")? {
            return Ok(None);
        }
        Ok(self
            .connection
            .query_row(
                "SELECT seconds FROM poll_interval ORDER BY at DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// How often the daemon's latest run commits what it polls, seconds:
    /// none before a daemon that batches its commits ran.
    pub fn commit_interval(&self) -> Result<Option<f64>> {
        Ok(self
            .meta(COMMIT_INTERVAL)?
            .and_then(|seconds| seconds.parse().ok()))
    }

    /// When the newest event happened, stored, if there is one: a page
    /// seeing it change reads its range again.
    pub fn latest_event_at(&self) -> Result<Option<i64>> {
        Ok(self
            .connection
            .query_row("SELECT MAX(at) FROM event", [], |row| row.get(0))?)
    }

    /// When chronyd's `tempcomp` sensor last changed, if one was seen to:
    /// readings before it are another sensor's.
    pub fn tempcomp_since(&self) -> Result<Option<i64>> {
        let stored = self.meta(TEMPCOMP_SINCE)?;
        Ok(stored.and_then(|s| s.parse().ok()))
    }

    /// What the daemon's watchers last found wrong.
    pub fn troubles(&self) -> Result<Vec<Trouble>> {
        let stored = self.meta(TROUBLES)?;
        Ok(stored
            .unwrap_or_default()
            .lines()
            .filter_map(Trouble::parse)
            .collect())
    }

    /// chronyd's latest `tracking` report: its `tracking_report` row,
    /// else the last clock update recorded.  Not the latest reference
    /// time, which is 0 while unsynchronized and goes back with a step.
    pub fn latest_tracking(&self) -> Result<Option<Tracking>> {
        if self.has_table(TRACKING_REPORT)?
            && let Some(report) = self.tracking_row(TRACKING_REPORT, "")?
        {
            return Ok(Some(report));
        }
        self.tracking_row(Table::Tracking.name(), "ORDER BY rowid DESC LIMIT 1")
    }

    /// The first row of `table`, `tracking` or `tracking_report`, in the
    /// order `order` gives.
    fn tracking_row(&self, table: &str, order: &str) -> Result<Option<Tracking>> {
        let columns = Table::Tracking.columns();
        let sql = format!(
            "SELECT reference_time, reference_id, reference_address, stratum, leap, {}
             FROM {table} {order}",
            columns.join(", ")
        );
        Ok(self
            .connection
            .query_row(&sql, [], |row| {
                let values = columns
                    .iter()
                    .enumerate()
                    .map(|(n, c)| Ok((*c, row.get::<_, f64>(5 + n)?)))
                    .collect::<rusqlite::Result<_>>()?;
                Ok(Tracking {
                    reference_time: row.get(0)?,
                    reference_id: row.get(1)?,
                    reference_address: row.get(2)?,
                    stratum: row.get(3)?,
                    leap: row.get(4)?,
                    values,
                })
            })
            .optional()?)
    }

    /// The first and last times `table` holds, unix seconds, but 0:
    /// tracking's while unsynchronized, which is no time.
    pub fn extent(&self, table: Table) -> Result<Option<(f64, f64)>> {
        if !self.exists(table)? {
            return Ok(None);
        }
        let end = |order| {
            self.connection
                .query_row(&extent_sql(table, order), [], |row| row.get::<_, i64>(0))
                .optional()
        };
        Ok(end(Order::First)?
            .zip(end(Order::Last)?)
            .map(|(first, last)| (seconds(first), seconds(last))))
    }

    /// Every source a per-source log table names, by name, with the
    /// span of its rows: the refclocks of `refclock_sample`, say.
    pub fn keys(&self, table: Table) -> Result<Vec<Named>> {
        if !self.exists(table)? {
            return Ok(Vec::new());
        }
        let Some(key) = table.key().filter(|_| !table.by_id()) else {
            return Ok(Vec::new());
        };
        let mut statement = self.connection.prepare(&keys_sql(table, key))?;
        Ok(statement
            .query_map([], |row| {
                Ok(Named {
                    name: row.get(0)?,
                    first: seconds(row.get(1)?),
                    last: seconds(row.get(2)?),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Every source, chronyd's current ones first, then those removed,
    /// the most recently seen first, each with the latest of each
    /// report.
    ///
    /// The daemon brings every current source's `last_seen` to the
    /// poll's time, so one seen before the latest was not in chronyd's
    /// latest list; and when chronyd has no sources left, so that none
    /// is newer, each one's removal says so.
    pub fn sources(&self) -> Result<Vec<Source>> {
        let mut statement = self.connection.prepare(&sources_sql())?;
        let rows = statement
            .query_map(
                params![
                    EventKind::SourceAdded.name(),
                    EventKind::SourceRemoved.name()
                ],
                |row| {
                    Ok(Source {
                        id: row.get(0)?,
                        address: row.get(1)?,
                        mode: row.get(2)?,
                        name: row.get(3)?,
                        first_seen: row.get(4)?,
                        last_seen: row.get(5)?,
                        removed: row.get(6)?,
                        report: None,
                        selection: None,
                        stats: None,
                        ntp: None,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|mut source| {
                source.report = self.report(source.id)?;
                source.selection = self.latest_labeled(Table::Selection, "state", source.id)?;
                source.stats = self.latest(Table::SourceStats, source.id)?;
                source.ntp = self.latest(Table::NtpSample, source.id)?;
                Ok(source)
            })
            .collect()
    }

    /// chronyd's latest `sources` report of `source_id`: its
    /// `source_report` row, else its latest sample.
    fn report(&self, source_id: i64) -> Result<Option<(String, Values)>> {
        if !self.has_table(REPORT)? {
            return self.latest_labeled(Table::SourceSample, "state", source_id);
        }
        let columns = Table::SourceSample.columns();
        let sql = format!(
            "SELECT state, {} FROM {REPORT} WHERE source_id = ?1",
            columns.join(", ")
        );
        let report = self
            .connection
            .query_row(&sql, params![source_id], |row| {
                let values = columns
                    .iter()
                    .enumerate()
                    .filter_map(|(n, c)| match row.get::<_, Option<f64>>(1 + n) {
                        Ok(value) => value.map(|v| Ok((*c, v))),
                        Err(e) => Some(Err(e)),
                    })
                    .collect::<rusqlite::Result<_>>()?;
                Ok((row.get(0)?, values))
            })
            .optional()?;
        match report {
            Some(report) => Ok(Some(report)),
            None => self.latest_labeled(Table::SourceSample, "state", source_id),
        }
    }

    /// The newest row of `table` for `source_id`, its columns by name.
    fn latest(&self, table: Table, source_id: i64) -> Result<Option<Values>> {
        Ok(self
            .latest_labeled(table, "''", source_id)?
            .map(|(_, values)| values))
    }

    /// As [`Self::latest`], with the text column `label` as well.
    fn latest_labeled(
        &self,
        table: Table,
        label: &str,
        source_id: i64,
    ) -> Result<Option<(String, Values)>> {
        let columns = table.columns();
        Ok(self
            .connection
            .query_row(&latest_sql(table, label), params![source_id], |row| {
                let values = columns
                    .iter()
                    .enumerate()
                    .map(|(n, c)| Ok((*c, row.get::<_, f64>(1 + n)?)))
                    .collect::<rusqlite::Result<_>>()?;
                Ok((row.get(0)?, values))
            })
            .optional()?)
    }

    /// Bucketed series of `columns`, all of `table`, over `window`, for
    /// one source where the table is per source and `source` says.
    ///
    /// One query for every column, so their buckets are one grid: two
    /// queries a moment apart would bucket from different ends.
    pub fn series(
        &self,
        table: Table,
        source: Option<&Key>,
        columns: &[Column],
        window: Window,
    ) -> Result<Series> {
        let columns: Vec<Column> = columns
            .iter()
            .copied()
            .filter(|c| c.table == table)
            .collect();
        let breaks = if table.recorded() {
            Breaks::Stops(self.stops(table, source, window)?)
        } else {
            Breaks::Holes
        };
        let buckets = broken(self.buckets(table, source, &columns, window)?, &breaks);
        Ok(assemble(&columns, buckets, window))
    }

    /// `columns` of `table`, and where the daemon was not recording
    /// `fill_columns` of `fill`, on one grid over `window`: the
    /// protocol's tracking, say, and before the daemon ran, while it was
    /// stopped or while chronyd was down, tracking.log's.  The plots are
    /// `columns`' and then `fill_columns`', each `None` where the other
    /// table's are drawn.
    ///
    /// Not wherever `table` merely has no rows: the daemon writes a row
    /// only when the report changes, so at a long update interval most
    /// buckets have none while it records, and the log lands in some of
    /// those.  The two lines would take turns, bucket by bucket, and
    /// neither be drawn.
    pub fn filled(
        &self,
        table: Table,
        columns: &[Column],
        fill: Table,
        fill_columns: &[Column],
        window: Window,
    ) -> Result<Series> {
        let columns: Vec<Column> = columns
            .iter()
            .copied()
            .filter(|c| c.table == table)
            .collect();
        let fill_columns: Vec<Column> = fill_columns
            .iter()
            .copied()
            .filter(|c| c.table == fill)
            .collect();
        let recording = self.recording()?;
        let primary = broken(
            self.buckets(table, None, &columns, window)?,
            &Breaks::Stops(self.clock_stops(table, &recording, window)?),
        );
        // Not where `table` has a row either: the daemon's first row
        // after a start is placed at its reference time, which can be
        // before the start.
        let taken: HashSet<i64> = primary.iter().map(|b| b.index).collect();
        let logged: Vec<Bucket> = self
            .buckets(fill, None, &fill_columns, window)?
            .into_iter()
            .filter(|b| !taken.contains(&b.index) && !recording.contains(b.at))
            .collect();
        let logged = broken(logged, &Breaks::Around(&recording));
        let mut merged: Vec<Bucket> = primary
            .into_iter()
            .map(|b| b.padded(0, fill_columns.len()))
            .chain(logged.into_iter().map(|b| b.padded(columns.len(), 0)))
            .collect();
        merged.sort_by_key(|b| b.index);
        let all: Vec<Column> = columns.into_iter().chain(fill_columns).collect();
        Ok(assemble(&all, merged, window))
    }

    /// When the daemon was recording: running, and chronyd answering.
    /// From the events it wrote: its start and stop, and chronyd down
    /// and up again.  A run that did not stop, the daemon crashing or
    /// killed or the host going down under it, ended at the last row or
    /// event it wrote; the latest run, if it has not stopped, at its last
    /// poll.  `unsupported` is not counted: the daemon also writes it for
    /// a log it cannot read.
    fn recording(&self) -> Result<Recording> {
        let kinds = [
            EventKind::DaemonStart,
            EventKind::DaemonStop,
            EventKind::ChronydDown,
            EventKind::ChronydCrash,
            EventKind::ChronydUp,
        ];
        let names: Vec<String> = kinds.iter().map(|k| format!("'{}'", k.name())).collect();
        let sql = format!(
            "SELECT at, kind FROM event WHERE kind IN ({}) ORDER BY at, rowid",
            names.join(", ")
        );
        let mut statement = self.connection.prepare(&sql)?;
        let events = statement
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut spans = Vec::new();
        // The run in progress's start, and the span in progress's.
        let mut run: Option<i64> = None;
        let mut since: Option<i64> = None;
        for (at, kind) in events {
            match EventKind::from_name(&kind) {
                Some(EventKind::DaemonStart) => {
                    if let (Some(start), Some(open)) = (run, since) {
                        spans.push((open, self.last_written(start, at)?));
                    }
                    run = Some(at);
                    since = Some(at);
                }
                Some(EventKind::DaemonStop) => {
                    if let Some(open) = since.take() {
                        spans.push((open, at));
                    }
                    run = None;
                }
                Some(EventKind::ChronydDown | EventKind::ChronydCrash) => {
                    if let Some(open) = since.take() {
                        spans.push((open, at));
                    }
                }
                Some(EventKind::ChronydUp) if run.is_some() => {
                    since = since.or(Some(at));
                }
                _ => {}
            }
        }
        if let (Some(start), Some(open)) = (run, since) {
            let end = match self.status()? {
                Some(status) => status.polled_at,
                None => self.last_written(start, i64::MAX)?,
            };
            spans.push((open, end));
        }
        // One opened and closed at once, the daemon starting with chronyd
        // down, is none.
        spans.retain(|(open, end)| end > open);
        Ok(Recording { spans })
    }

    /// The latest time the daemon wrote a row or an event from `from`
    /// until before `to`, unix nanoseconds; `from` if none.  Of every
    /// table it writes by `at`: `tracking` has a row only per update,
    /// none for as long as chronyd is unsynchronized.
    fn last_written(&self, from: i64, to: i64) -> Result<i64> {
        let latest: Option<i64> =
            self.connection
                .query_row(&last_written_sql(), params![from, to], |row| row.get(0))?;
        Ok(latest.unwrap_or(from))
    }

    /// Where a line of the daemon's own rows of `table` breaks over
    /// `window`, unix nanoseconds, sorted: as [`Self::clock_stops`], and
    /// for one source where `source` says, where chronyd stopped
    /// reporting it.
    fn stops(&self, table: Table, source: Option<&Key>, window: Window) -> Result<Vec<i64>> {
        let stops = self.clock_stops(table, &self.recording()?, window)?;
        match source {
            Some(Key::Id(id)) => self.with_removals(stops, *id),
            _ => Ok(stops),
        }
    }

    /// Where `recording` ended, and for `tracking` where chronyd stopped
    /// being synchronized to a source over `window`: its rows are
    /// placed by reference time, and while unsynchronized or on its
    /// local reference it has none there, its values stale.
    fn clock_stops(&self, table: Table, recording: &Recording, window: Window) -> Result<Vec<i64>> {
        let mut stops = recording.ends();
        if table == Table::Tracking {
            let spans = self.not_synchronized_spans(recording, window)?;
            stops.extend(
                spans
                    .unsynchronized
                    .iter()
                    .chain(&spans.local)
                    .map(|(start, _)| *start),
            );
            stops.sort_unstable();
        }
        Ok(stops)
    }

    /// When chronyd was not synchronized to a source over `window`,
    /// unix seconds: where [`Self::series`] and [`Self::filled`] of
    /// `tracking` break.
    pub fn not_synchronized(&self, window: Window) -> Result<NotSynchronized<f64>> {
        let spans = self.not_synchronized_spans(&self.recording()?, window)?;
        let in_seconds = |spans: Vec<(i64, i64)>| -> Vec<(f64, f64)> {
            spans
                .into_iter()
                .map(|(start, end)| (seconds(start), seconds(end)))
                .collect()
        };
        Ok(NotSynchronized {
            unsynchronized: in_seconds(spans.unsynchronized),
            local: in_seconds(spans.local),
        })
    }

    /// When chronyd was not synchronized to a source over `window`, as
    /// the daemon recorded it, unix nanoseconds.
    ///
    /// Unsynchronized: from a `tracking` row at reference time 0, which
    /// chronyd reports while unsynchronized (`REF_GetReferenceParams`,
    /// chrony 4.8 `reference.c:1216`), until the next update's
    /// reference time; from a leap change to unsynchronized until one
    /// from it; none shorter than [`SHORTEST_UNSYNCHRONIZED`].  A
    /// daemon writes a row at reference time 0 only on its first read,
    /// an older one on each loss of sync; both write the leap change.
    ///
    /// On its local reference: from a reference change to it until one
    /// from it, and from the daemon's first read when that is of it
    /// ([`ReferenceId::LOCAL`]).  A time unsynchronized ends where one
    /// on the local reference starts, as chronyd's does.
    ///
    /// Either at the latest until `recording` ended.
    fn not_synchronized_spans(
        &self,
        recording: &Recording,
        window: Window,
    ) -> Result<NotSynchronized<i64>> {
        let (from, to, _) = window.stored();
        let stopped = recording.ends();
        let mut local_starts = Vec::new();
        let mut local_ends = Vec::new();
        let mut first = self.connection.prepare(FIRST_TRACKING_FROM)?;
        for (start, end) in recording
            .spans
            .iter()
            .filter(|(start, end)| *start <= to && *end > from)
        {
            if let Some((at, reference_id)) = first
                .query_row(params![start], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                })
                .optional()?
                && at <= *end
                && reference_id == i64::from(ReferenceId::LOCAL.0)
            {
                local_starts.push(at);
            }
        }
        for (at, detail) in self.events_of_kind(EventKind::ReferenceChange, window)? {
            match text::reference_change_references(&detail) {
                Some((_, now)) if now == text::LOCAL_REFERENCE => local_starts.push(at),
                Some((before, _)) if before == text::LOCAL_REFERENCE => local_ends.push(at),
                _ => {}
            }
        }
        let mut starts = Vec::new();
        let mut ends = local_starts.clone();
        let mut statement = self.connection.prepare(UNSYNCHRONIZED_ROWS)?;
        let zeros = statement
            .query_map(params![to], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut next = self.connection.prepare(SYNCHRONIZED_AFTER)?;
        for at in zeros {
            starts.push(at);
            if let Some(update) = next
                .query_row(params![at], |row| row.get::<_, i64>(0))
                .optional()?
            {
                ends.push(update);
            }
        }
        let lost: Vec<String> = SYNCHRONIZED
            .iter()
            .map(|leap| text::leap_change(*leap, Leap::Unsynchronized))
            .collect();
        let regained: Vec<String> = SYNCHRONIZED
            .iter()
            .map(|leap| text::leap_change(Leap::Unsynchronized, *leap))
            .collect();
        for (at, detail) in self.events_of_kind(EventKind::LeapChange, window)? {
            if lost.contains(&detail) {
                starts.push(at);
            } else if regained.contains(&detail) {
                ends.push(at);
            }
        }
        let unsynchronized = spans_between(starts, ends, &stopped)
            .into_iter()
            .filter(|(start, end)| (end - start) as f64 >= SHORTEST_UNSYNCHRONIZED * NANOSECONDS);
        Ok(NotSynchronized {
            unsynchronized: clipped(unsynchronized, window),
            local: clipped(spans_between(local_starts, local_ends, &stopped), window),
        })
    }

    /// The events of `kind` over `window`, and the last before it:
    /// `(at, detail)`, unix nanoseconds, the detail empty if none.
    fn events_of_kind(&self, kind: EventKind, window: Window) -> Result<Vec<(i64, String)>> {
        let (from, to, _) = window.stored();
        let kind = kind.name();
        let mut events = Vec::new();
        for (sql, parameters) in [
            (EVENT_OF_KIND_BEFORE, params![from, kind]),
            (EVENTS_OF_KIND, params![from, to, kind]),
        ] {
            let mut statement = self.connection.prepare(sql)?;
            events.extend(
                statement
                    .query_map(parameters, |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            );
        }
        Ok(events)
    }

    /// `stops`, sorted, and when `source_id` was reported removed.
    fn with_removals(&self, mut stops: Vec<i64>, source_id: i64) -> Result<Vec<i64>> {
        let mut statement = self
            .connection
            .prepare("SELECT at FROM event WHERE kind = ?1 AND source_id = ?2")?;
        let removals = statement
            .query_map(params![EventKind::SourceRemoved.name(), source_id], |row| {
                row.get::<_, i64>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        stops.extend(removals);
        stops.sort_unstable();
        Ok(stops)
    }

    /// The buckets of `columns` of `table` over `window`, in order.
    fn buckets(
        &self,
        table: Table,
        source: Option<&Key>,
        columns: &[Column],
        window: Window,
    ) -> Result<Vec<Bucket>> {
        if !self.exists(table)? {
            return Ok(Vec::new());
        }
        let (from, to, points) = window.stored();
        let mut statement = self
            .connection
            .prepare(&buckets_sql(table, source, columns))?;
        let mut rows = statement.query(params![from, to, points, Key::value(source)])?;
        let mut buckets = Vec::new();
        while let Some(row) = rows.next()? {
            let values = (0..columns.len())
                .map(|n| {
                    let base = 3 + n * 3;
                    Ok([row.get(base)?, row.get(base + 1)?, row.get(base + 2)?])
                })
                .collect::<rusqlite::Result<Vec<[Option<f64>; 3]>>>()?;
            buckets.push(Bucket {
                index: row.get(0)?,
                at: row.get(1)?,
                rows: row.get(2)?,
                broken: vec![false; values.len()],
                values,
            });
        }
        Ok(buckets)
    }

    /// One column of every source of a table keyed by the daemon's
    /// source IDs over `window`, on one grid of buckets, a line per
    /// source.
    pub fn overlay(&self, column: Column, window: Window) -> Result<Overlay> {
        let table = column.table;
        let column = column.name;
        let (from, to, points) = window.stored();
        let mut statement = self.connection.prepare(&overlay_sql(table, column))?;
        let rows = statement
            .query_map(params![from, to, points], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<f64>>(2)?,
                    row.get::<_, f64>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let recording = self.recording()?;
        // Every bucket any source has, and per source its buckets with a
        // break before each gap, then laid on that grid.
        let mut grid: Vec<i64> = rows.iter().map(|r| r.1).collect();
        let mut sources: Vec<i64> = rows.iter().map(|r| r.0).collect();
        sources.dedup();
        let mut lines = Vec::new();
        for source in &sources {
            let mine: Vec<(i64, f64)> = rows
                .iter()
                .filter(|r| r.0 == *source)
                .map(|r| (r.1, r.3))
                .collect();
            let own: HashMap<i64, Option<f64>> = rows
                .iter()
                .filter(|r| r.0 == *source)
                .map(|r| (r.1, r.2))
                .collect();
            let stops = Breaks::Stops(self.with_removals(recording.ends(), *source)?);
            // A break is the bucket before the one after the gap, so
            // there is none between two buckets side by side: a stop
            // shorter than a bucket.
            let breaks: Vec<i64> = breaks(&mine, &stops)
                .into_iter()
                .enumerate()
                .filter(|(n, broken)| *broken && mine[n - 1].0 < mine[*n].0 - 1)
                .map(|(n, _)| mine[n].0 - 1)
                .collect();
            grid.extend(&breaks);
            lines.push((*source, own, breaks));
        }
        grid.sort_unstable();
        grid.dedup();
        let index: HashMap<i64, usize> = grid.iter().enumerate().map(|(n, b)| (*b, n)).collect();
        let width = (to - from + 1) as f64 / points as f64;
        let at = grid
            .iter()
            .map(|bucket| seconds_f(from as f64 + (*bucket as f64 + 0.5) * width))
            .collect();
        let lines = lines
            .into_iter()
            .map(|(source_id, own, breaks)| Line {
                source_id,
                mean: grid
                    .iter()
                    .map(|bucket| own.get(bucket).copied().flatten())
                    .collect(),
                gaps: breaks
                    .iter()
                    .filter_map(|b| index.get(b).copied())
                    .collect(),
            })
            .collect();
        Ok(Overlay { at, lines })
    }

    /// Every value of `column` from `from` to `to`, unix seconds, for
    /// one source where the table is per source and `source_id` says,
    /// sorted, and whether there were more than `limit`, in which case
    /// they are the newest `limit`.  For a distribution, which buckets
    /// would bias: a bucket's mean is not a reading.
    pub fn values(
        &self,
        column: Column,
        source: Option<&Key>,
        from: f64,
        to: f64,
        limit: usize,
    ) -> Result<(Vec<f64>, bool)> {
        if !self.exists(column.table)? {
            return Ok((Vec::new(), false));
        }
        let (from, to, _) = Window {
            from,
            to,
            points: MIN_POINTS,
        }
        .stored();
        let mut statement = self.connection.prepare(&values_sql(column, source))?;
        let asked = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let mut values = statement
            .query_map(params![from, to, Key::value(source), asked], |row| {
                row.get::<_, f64>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let more = values.len() > limit;
        values.truncate(limit);
        values.sort_by(f64::total_cmp);
        Ok((values, more))
    }

    /// chronyd's server counters from `from` to `to`, unix seconds,
    /// oldest first, the last row before `from` ahead of them: what was
    /// served in the range is the differences.  None from a database
    /// older than [`SERVER_STATS`](crate::schema::SERVER_STATS).
    pub fn server_counts(&self, from: f64, to: f64) -> Result<Vec<ServerCounts>> {
        if !self.has_table("server_stats")? {
            return Ok(Vec::new());
        }
        let (from, to, _) = Window {
            from,
            to,
            points: MIN_POINTS,
        }
        .stored();
        let sql = format!(
            "SELECT {SERVER_COUNTS} FROM (
                 SELECT {SERVER_COUNTS} FROM server_stats WHERE at < ?1
                 ORDER BY at DESC LIMIT 1)
             UNION ALL
             SELECT {SERVER_COUNTS} FROM server_stats WHERE at >= ?1 AND at <= ?2
             ORDER BY at"
        );
        let mut statement = self.connection.prepare(&sql)?;
        Ok(statement
            .query_map(params![from, to], server_counts)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// `columns` of `table`'s rows from `from` to `to`, unix seconds,
    /// oldest first, the last row before `from` ahead of them when
    /// `before`: a counter's difference across `from` is then in the
    /// range.  None from a database without the table.
    fn rows_between<T>(
        &self,
        table: &str,
        columns: &str,
        (from, to): (f64, f64),
        before: bool,
        each: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        if !self.has_table(table)? {
            return Ok(Vec::new());
        }
        let (from, to, _) = Window {
            from,
            to,
            points: MIN_POINTS,
        }
        .stored();
        let earlier = if before {
            format!(
                "SELECT {columns} FROM (SELECT {columns} FROM {table} WHERE at < ?1
                     ORDER BY at DESC LIMIT 1) UNION ALL "
            )
        } else {
            String::new()
        };
        let sql = format!(
            "{earlier}SELECT {columns} FROM {table} WHERE at >= ?1 AND at <= ?2 ORDER BY at"
        );
        let mut statement = self.connection.prepare(&sql)?;
        Ok(statement
            .query_map(params![from, to], each)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// `table`'s newest row, if it has one.
    fn newest<T>(
        &self,
        table: &str,
        columns: &str,
        each: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Option<T>> {
        if !self.has_table(table)? {
            return Ok(None);
        }
        Ok(self
            .connection
            .query_row(
                &format!("SELECT {columns} FROM {table} ORDER BY at DESC LIMIT 1"),
                [],
                each,
            )
            .optional()?)
    }

    /// The host's health from `from` to `to`, unix seconds, the last
    /// row before ahead of them.
    pub fn host_health(&self, from: f64, to: f64) -> Result<Vec<HostHealthRow>> {
        self.rows_between(
            "host_health",
            HOST_HEALTH,
            (from, to),
            true,
            host_health_row,
        )
    }

    /// The host's health as last read.
    pub fn latest_host_health(&self) -> Result<Option<HostHealthRow>> {
        self.newest("host_health", HOST_HEALTH, host_health_row)
    }

    /// chronyd's client log's counts from `from` to `to`, unix seconds.
    pub fn client_counts(&self, from: f64, to: f64) -> Result<Vec<ClientCountsRow>> {
        self.rows_between(
            "client_counts",
            CLIENT_COUNTS,
            (from, to),
            false,
            client_counts_row,
        )
    }

    /// chronyd's client log as last counted.
    pub fn latest_client_counts(&self) -> Result<Option<ClientCountsRow>> {
        self.newest("client_counts", CLIENT_COUNTS, client_counts_row)
    }

    /// The busiest clients as last counted, busiest first.
    pub fn top_clients(&self) -> Result<Vec<TopClientRow>> {
        if !self.has_table("client_top")? {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare(
            "SELECT at, address, ntp_hits, ntp_drops, interval, last_ago, local FROM client_top
             ORDER BY rank",
        )?;
        Ok(statement
            .query_map([], |row| {
                Ok(TopClientRow {
                    at: row.get(0)?,
                    address: row.get(1)?,
                    ntp_hits: row.get(2)?,
                    ntp_drops: row.get(3)?,
                    interval: row.get(4)?,
                    last_ago: row.get(5)?,
                    local: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Each receiver's latest row of `gnss`.
    pub fn gnss_latest(&self) -> Result<Vec<GnssLatest>> {
        if !self.has_table("gnss")? {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare(
            "SELECT device, at, mode, status, satellites_used, satellites_seen, pdop, tdop
             FROM gnss AS g WHERE at = (SELECT MAX(at) FROM gnss WHERE device = g.device)
             ORDER BY device",
        )?;
        Ok(statement
            .query_map([], |row| {
                Ok(GnssLatest {
                    device: row.get(0)?,
                    at: row.get(1)?,
                    mode: row.get(2)?,
                    status: row.get(3)?,
                    satellites_used: row.get(4)?,
                    satellites_seen: row.get(5)?,
                    pdop: row.get(6)?,
                    tdop: row.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Each receiver's satellites by constellation, as last written.
    pub fn latest_constellations(&self) -> Result<Vec<ConstellationRow>> {
        if !self.has_table("gnss_constellation")? {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare(
            "SELECT device, at, constellation, seen, used, snr_mean, snr_used_mean
             FROM gnss_constellation AS c
             WHERE at = (SELECT MAX(at) FROM gnss_constellation WHERE device = c.device)
             ORDER BY device, rowid",
        )?;
        Ok(statement
            .query_map([], |row| {
                Ok(ConstellationRow {
                    device: row.get(0)?,
                    at: row.get(1)?,
                    name: row.get(2)?,
                    seen: row.get(3)?,
                    used: row.get(4)?,
                    snr_mean: row.get(5)?,
                    snr_used_mean: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// `device`'s satellites from `from` to `to`, unix seconds, every
    /// constellation together at each time.
    pub fn sky(&self, device: &str, from: f64, to: f64) -> Result<Vec<SkyPoint>> {
        if !self.has_table("gnss_constellation")? {
            return Ok(Vec::new());
        }
        let (from, to, _) = Window {
            from,
            to,
            points: MIN_POINTS,
        }
        .stored();
        let mut statement = self.connection.prepare(
            "SELECT at, SUM(seen), SUM(used),
                 SUM(snr_used_mean * used) / NULLIF(SUM(CASE WHEN snr_used_mean IS NULL
                     THEN 0 ELSE used END), 0)
             FROM gnss_constellation WHERE device = ?1 AND at >= ?2 AND at <= ?3
             GROUP BY at ORDER BY at",
        )?;
        Ok(statement
            .query_map(params![device, from, to], |row| {
                Ok(SkyPoint {
                    at: row.get(0)?,
                    seen: row.get(1)?,
                    used: row.get(2)?,
                    snr_used_mean: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Each receiver's satellites from `from` to `to`, unix seconds, by
    /// time; the newest time's are where they are now.
    pub fn satellites(&self, from: f64, to: f64) -> Result<Vec<SatelliteRow>> {
        self.rows_between(
            "gnss_satellite",
            "at, device, constellation, svid, azimuth, elevation, snr, used",
            (from, to),
            false,
            |row| {
                Ok(SatelliteRow {
                    at: row.get(0)?,
                    device: row.get(1)?,
                    constellation: row.get(2)?,
                    svid: row.get(3)?,
                    azimuth: row.get(4)?,
                    elevation: row.get(5)?,
                    snr: row.get(6)?,
                    used: row.get(7)?,
                })
            },
        )
    }

    /// The NTP Pool's monitors as last fetched, best score first.
    pub fn pool_monitors(&self) -> Result<Vec<PoolMonitorRow>> {
        if !self.has_table("pool_monitor")? {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare(
            "SELECT id, name, type, status, score, avg_rtt, at, offset, rtt, address
             FROM pool_monitor ORDER BY address, type DESC, status, score DESC, name",
        )?;
        Ok(statement
            .query_map([], |row| {
                Ok(PoolMonitorRow {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    kind: row.get(2)?,
                    status: row.get(3)?,
                    score: row.get(4)?,
                    avg_rtt: row.get(5)?,
                    at: row.get(6)?,
                    offset: row.get(7)?,
                    rtt: row.get(8)?,
                    address: row.get(9)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// What chronyd was synchronized to at each update from `from` to
    /// `to`, unix seconds, the last before ahead of them.
    pub fn sync_states(&self, from: f64, to: f64) -> Result<Vec<SyncState>> {
        self.rows_between(
            "tracking",
            "at, stratum, reference_time, leap",
            (from, to),
            true,
            |row| {
                let reference_time: i64 = row.get(2)?;
                let leap: String = row.get(3)?;
                Ok(SyncState {
                    at: row.get(0)?,
                    stratum: row.get(1)?,
                    synchronized: reference_time != 0 && leap != "unsynchronized",
                })
            },
        )
    }

    /// One satellite's readings from `from` to `to`, unix seconds, in
    /// order: where it was, its signal and whether it was used.
    pub fn satellite_history(
        &self,
        constellation: &str,
        svid: i64,
        from: f64,
        to: f64,
    ) -> Result<Vec<SatelliteRow>> {
        if !self.has_table("gnss_satellite")? {
            return Ok(Vec::new());
        }
        let (from, to, _) = Window {
            from,
            to,
            points: MIN_POINTS,
        }
        .stored();
        let mut statement = self.connection.prepare(
            "SELECT at, device, constellation, svid, azimuth, elevation, snr, used FROM gnss_satellite
             WHERE at >= ?1 AND at <= ?2 AND constellation = ?3 AND svid = ?4 ORDER BY at",
        )?;
        Ok(statement
            .query_map(params![from, to, constellation, svid], |row| {
                Ok(SatelliteRow {
                    at: row.get(0)?,
                    device: row.get(1)?,
                    constellation: row.get(2)?,
                    svid: row.get(3)?,
                    azimuth: row.get(4)?,
                    elevation: row.get(5)?,
                    snr: row.get(6)?,
                    used: row.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The receivers' satellites' signal from `from` to `to`, unix
    /// seconds, by where in the sky: azimuth and elevation in cells of
    /// `step` degrees, each cell's mean signal where one was heard, and
    /// how many readings it has and how many of them heard none.  A
    /// cell readings cross often but hear little in is where the
    /// antenna's view is blocked.
    pub fn sky_mask(&self, from: f64, to: f64, step: f64) -> Result<Vec<SkyCell>> {
        if !self.has_table("gnss_satellite")? || step <= 0.0 {
            return Ok(Vec::new());
        }
        let (from, to, _) = Window {
            from,
            to,
            points: MIN_POINTS,
        }
        .stored();
        let mut statement = self.connection.prepare(
            "SELECT CAST(azimuth / ?3 AS INTEGER) AS a, CAST(min(elevation, 89.999) / ?3 AS INTEGER) AS e,
                    avg(snr), count(*), sum(snr IS NULL)
             FROM gnss_satellite
             WHERE at >= ?1 AND at <= ?2 AND azimuth IS NOT NULL AND elevation >= 0
             GROUP BY a, e ORDER BY a, e",
        )?;
        Ok(statement
            .query_map(params![from, to, step], |row| {
                let azimuth: i64 = row.get(0)?;
                let elevation: i64 = row.get(1)?;
                #[expect(clippy::cast_precision_loss, reason = "cells within 360 degrees")]
                Ok(SkyCell {
                    azimuth: azimuth as f64 * step,
                    elevation: elevation as f64 * step,
                    snr_mean: row.get(2)?,
                    readings: row.get(3)?,
                    unheard: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The appliances' reads from `from` to `to`, unix seconds, oldest
    /// first.
    pub fn appliances(&self, from: f64, to: f64) -> Result<Vec<ApplianceRow>> {
        self.rows_between(
            "appliance",
            APPLIANCE_COLUMNS,
            (from, to),
            false,
            appliance_row,
        )
    }

    /// Every appliance's sources read in the range, oldest first.
    pub fn appliance_sources(&self, from: f64, to: f64) -> Result<Vec<ApplianceSourceRow>> {
        self.rows_between(
            "appliance_source",
            APPLIANCE_SOURCE_COLUMNS,
            (from, to),
            false,
            appliance_source_row,
        )
    }

    /// The appliance `name`'s sources as last read: none before a read.
    pub fn latest_appliance_sources(&self, name: &str) -> Result<Vec<ApplianceSourceRow>> {
        if !self.has_table("appliance_source")? {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare(&format!(
            "SELECT {APPLIANCE_SOURCE_COLUMNS} FROM appliance_source
             WHERE name = ?1 AND at = (SELECT max(at) FROM appliance_source WHERE name = ?1)
             ORDER BY rowid"
        ))?;
        Ok(statement
            .query_map([name], appliance_source_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Each appliance's newest read, by name.
    pub fn latest_appliances(&self) -> Result<Vec<ApplianceRow>> {
        if !self.has_table("appliance")? {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare(&format!(
            "SELECT {APPLIANCE_COLUMNS}
             FROM appliance a WHERE at = (SELECT max(at) FROM appliance b WHERE b.name = a.name)
             ORDER BY name"
        ))?;
        Ok(statement
            .query_map([], appliance_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The names a watched appliance's sources are shown by, each
    /// `(address, name)`, as chronymond was last told.
    pub fn source_names(&self) -> Result<Vec<(String, String)>> {
        Ok(self
            .meta(SOURCE_NAMES)?
            .unwrap_or_default()
            .split(',')
            .filter_map(|pair| pair.split_once('='))
            .map(|(a, n)| (a.trim().to_owned(), n.trim().to_owned()))
            .filter(|(a, n)| !a.is_empty() && !n.is_empty())
            .collect())
    }

    /// The appliance this database watches alone, in place of chronyd,
    /// if any.
    pub fn watched_appliance(&self) -> Result<Option<String>> {
        self.meta(WATCHED_APPLIANCE)
    }

    /// The IP-to-country database clients were last placed by, as the
    /// daemon described it.
    pub fn geoip_database(&self) -> Result<Option<String>> {
        self.meta(GEOIP_DATABASE)
    }

    /// chronyd's clients from the internet by country, as last counted,
    /// most first.
    pub fn client_countries(&self) -> Result<Vec<ClientCountryRow>> {
        if !self.has_table("client_country")? {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare(
            "SELECT country, at, clients, active FROM client_country ORDER BY clients DESC, country",
        )?;
        Ok(statement
            .query_map([], |row| {
                Ok(ClientCountryRow {
                    country: row.get(0)?,
                    at: row.get(1)?,
                    clients: row.get(2)?,
                    active: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Where gpsd's receiver is, in whole degrees: latitude and
    /// longitude, if it has had a fix.
    pub fn receiver_place(&self) -> Result<Option<(i64, i64)>> {
        Ok(self.meta(RECEIVER_PLACE)?.and_then(|text| {
            let mut words = text.rsplitn(3, ' ');
            let longitude = words.next()?.parse().ok()?;
            let latitude = words.next()?.parse().ok()?;
            Some((latitude, longitude))
        }))
    }

    /// How many days of measurements chronymond keeps, as last told;
    /// `None` or 0 keeps all.
    pub fn retention_days(&self) -> Result<Option<u64>> {
        Ok(self
            .meta(RETENTION_DAYS)?
            .and_then(|days| days.parse().ok()))
    }

    /// The database's size, and how far back it goes.
    pub fn database_size(&self) -> Result<DatabaseSize> {
        let pragma = |name: &str| -> Result<i64> {
            Ok(self
                .connection
                .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))?)
        };
        let page = pragma("page_size")?;
        let oldest = if self.has_table("tracking")? {
            self.connection
                .query_row("SELECT at FROM tracking ORDER BY at LIMIT 1", [], |row| {
                    row.get(0)
                })
                .optional()?
        } else {
            None
        };
        Ok(DatabaseSize {
            bytes: pragma("page_count")? * page,
            free_bytes: pragma("freelist_count")? * page,
            oldest,
        })
    }

    /// The NTP Pool's scores from `from` to `to`, unix seconds.
    pub fn pool_scores(&self, from: f64, to: f64) -> Result<Vec<PoolScoreRow>> {
        self.rows_between("pool_score", POOL_SCORE, (from, to), false, pool_score_row)
    }

    /// The NTP Pool's latest score of each address, by address.
    pub fn latest_pool_scores(&self) -> Result<Vec<PoolScoreRow>> {
        if !self.has_table("pool_score")? {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare(&format!(
            "SELECT {POOL_SCORE} FROM pool_score p
             WHERE at = (SELECT max(at) FROM pool_score q WHERE q.address = p.address)
             ORDER BY address"
        ))?;
        Ok(statement
            .query_map([], pool_score_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The addresses the NTP Pool's scores are of, as chronymond was last
    /// told, an older database's one, or those it holds scores of.
    pub fn pool_addresses(&self) -> Result<Vec<String>> {
        let told = self
            .meta(POOL_ADDRESSES)?
            .or(self.meta(POOL_ADDRESS)?)
            .unwrap_or_default();
        let mut addresses: Vec<String> = told
            .split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_owned)
            .collect();
        for latest in self.latest_pool_scores()? {
            if !latest.address.is_empty() && !addresses.contains(&latest.address) {
                addresses.push(latest.address);
            }
        }
        Ok(addresses)
    }

    /// chronyd's latest server counters, if any were recorded.
    pub fn latest_server_counts(&self) -> Result<Option<ServerCounts>> {
        if !self.has_table("server_stats")? {
            return Ok(None);
        }
        Ok(self
            .connection
            .query_row(
                &format!("SELECT {SERVER_COUNTS} FROM server_stats ORDER BY at DESC LIMIT 1"),
                [],
                server_counts,
            )
            .optional()?)
    }

    /// Each NTP source's requests sent, as of each packet from it from
    /// `from` to `to`, unix seconds, by source and then time, each
    /// source's last before `from` ahead of its own.
    pub fn transmitted(&self, from: f64, to: f64) -> Result<Vec<Transmitted>> {
        let (from, to, _) = Window {
            from,
            to,
            points: MIN_POINTS,
        }
        .stored();
        let ids: Vec<i64> = {
            let sql = format!(
                "SELECT id FROM source WHERE mode <> '{}' AND id NOT IN ({}) ORDER BY id",
                text::mode(SourceMode::Refclock),
                placeholders()
            );
            let mut statement = self.connection.prepare(&sql)?;
            statement
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut before = self.connection.prepare(
            "SELECT at, total_transmitted FROM ntp_sample
             WHERE source_id = ?1 AND at < ?2 ORDER BY at DESC LIMIT 1",
        )?;
        let mut within = self.connection.prepare(
            "SELECT at, total_transmitted FROM ntp_sample
             WHERE source_id = ?1 AND at >= ?2 AND at <= ?3 ORDER BY at",
        )?;
        let mut rows = Vec::new();
        for id in ids {
            let each = |row: &rusqlite::Row<'_>| {
                Ok(Transmitted {
                    source_id: id,
                    at: row.get(0)?,
                    total: row.get(1)?,
                })
            };
            if let Some(first) = before.query_row(params![id, from], each).optional()? {
                rows.push(first);
            }
            for row in within.query_map(params![id, from, to], each)? {
                rows.push(row?);
            }
        }
        Ok(rows)
    }

    /// Events from `from` to `to`, unix seconds, oldest first, at most
    /// `limit` of the newest.
    pub fn events(&self, from: f64, to: f64, limit: usize) -> Result<Vec<Event>> {
        let window = Window {
            from,
            to,
            points: MIN_POINTS,
        };
        let (from, to, _) = window.stored();
        let sql = format!(
            "SELECT at, kind, source_id, detail FROM (
                 SELECT rowid, at, kind, source_id, detail FROM event
                 WHERE at >= ?1 AND at <= ?2
                     AND (source_id IS NULL OR source_id NOT IN ({}))
                 ORDER BY at DESC, rowid DESC LIMIT ?3
             ) ORDER BY at, rowid",
            placeholders()
        );
        let mut statement = self.connection.prepare(&sql)?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        Ok(statement
            .query_map(params![from, to, limit], |row| {
                Ok(Event {
                    at: row.get(0)?,
                    kind: row.get(1)?,
                    source_id: row.get(2)?,
                    detail: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

/// One bucket of a series: its index on the window's grid, its rows'
/// mean time in unix nanoseconds and their count, each column's mean,
/// min and max, and whether each column's line breaks before it.
struct Bucket {
    index: i64,
    at: f64,
    rows: i64,
    values: Vec<[Option<f64>; 3]>,
    broken: Vec<bool>,
}

impl Bucket {
    /// It with `before` columns of nothing ahead of its own and `after`
    /// behind, for a series of two tables' columns.
    fn padded(self, before: usize, after: usize) -> Self {
        let pad = |n| std::iter::repeat_n(([None; 3], false), n);
        let (values, broken) = pad(before)
            .chain(self.values.into_iter().zip(self.broken))
            .chain(pad(after))
            .unzip();
        Self {
            values,
            broken,
            ..self
        }
    }
}

/// When chronyd was not synchronized to a source over a window, as
/// [`Reader::not_synchronized`] finds it: spans of unix time, oldest
/// first, clipped to the window.
#[derive(Debug, Clone, PartialEq)]
pub struct NotSynchronized<T> {
    /// Unsynchronized.
    pub unsynchronized: Vec<(T, T)>,
    /// Serving its local reference (`local` in `chrony.conf`).
    pub local: Vec<(T, T)>,
}

/// When the daemon was recording, as [`Reader::recording`] finds it:
/// spans of unix nanoseconds, inclusive, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Recording {
    spans: Vec<(i64, i64)>,
}

impl Recording {
    /// Whether it was recording at `at`, unix nanoseconds.
    fn contains(&self, at: f64) -> bool {
        self.spans
            .iter()
            .any(|(start, end)| *start as f64 <= at && at <= *end as f64)
    }

    /// Whether it was recording at any time after `a` and before `b`.
    fn between(&self, a: f64, b: f64) -> bool {
        self.spans
            .iter()
            .any(|(start, end)| (*start as f64) < b && (*end as f64) > a)
    }

    /// Where each span ended, oldest first.
    fn ends(&self) -> Vec<i64> {
        self.spans.iter().map(|(_, end)| *end).collect()
    }
}

/// Where a line breaks between two of its buckets.
enum Breaks<'a> {
    /// At a hole much wider than its own cadence, as [`gaps`] finds
    /// them: a log's, for which nothing says when chronyd was running.
    Holes,
    /// Only where the daemon stopped recording, at these times, unix
    /// nanoseconds, sorted: one of its own tables', whose rows are
    /// written only on change, so that a hole while it recorded is
    /// nothing having changed, however long.
    Stops(Vec<i64>),
    /// At holes, and wherever the daemon recorded: a log filling in
    /// around it.
    Around(&'a Recording),
}

/// For each of `buckets`, `(index, time)` sorted by index, whether its
/// line breaks before it.
fn breaks(buckets: &[(i64, f64)], how: &Breaks<'_>) -> Vec<bool> {
    let holes = gaps(&buckets.iter().map(|b| b.0).collect::<Vec<_>>());
    holes
        .iter()
        .enumerate()
        .map(|(n, hole)| {
            let Some(before) = n.checked_sub(1).map(|m| buckets[m].1) else {
                return false;
            };
            let after = buckets[n].1;
            match how {
                Breaks::Holes => *hole,
                Breaks::Stops(stops) => stops
                    .get(stops.partition_point(|t| (*t as f64) < before))
                    .is_some_and(|t| (*t as f64) < after),
                Breaks::Around(recording) => *hole || recording.between(before, after),
            }
        })
        .collect()
}

/// `buckets`, each broken before for every column where `how` says its
/// line breaks.
fn broken(buckets: Vec<Bucket>, how: &Breaks<'_>) -> Vec<Bucket> {
    let breaks = breaks(
        &buckets.iter().map(|b| (b.index, b.at)).collect::<Vec<_>>(),
        how,
    );
    buckets
        .into_iter()
        .zip(breaks)
        .map(|(b, broken)| Bucket {
            broken: vec![broken; b.values.len()],
            ..b
        })
        .collect()
}

/// `buckets`, of `columns` over `window`, as a series: a bucket marking
/// each break, before the bucket it precedes, the break of every column
/// whose line breaks there.
fn assemble(columns: &[Column], buckets: Vec<Bucket>, window: Window) -> Series {
    let (from, to, points) = window.stored();
    let width = (to - from + 1) as f64 / points as f64;
    let mut series = Series {
        at: Vec::new(),
        plots: columns
            .iter()
            .map(|column| Plot {
                table: column.table.name(),
                column: column.name,
                mean: Vec::new(),
                min: Vec::new(),
                max: Vec::new(),
                gaps: Vec::new(),
            })
            .collect(),
        rows: buckets.iter().map(|b| b.rows).sum(),
    };
    let mut previous: Option<f64> = None;
    for bucket in buckets {
        if bucket.broken.contains(&true) {
            let gap = series.at.len();
            // Between the two, since in a series of two tables' columns
            // the one before may be the other's, a bucket or less back.
            let marker = previous.map_or(bucket.at - width, |p| f64::midpoint(p, bucket.at));
            series.at.push(seconds_f(marker));
            for (plot, broken) in series.plots.iter_mut().zip(&bucket.broken) {
                plot.mean.push(None);
                plot.min.push(None);
                plot.max.push(None);
                if *broken {
                    plot.gaps.push(gap);
                }
            }
        }
        previous = Some(bucket.at);
        series.at.push(seconds_f(bucket.at));
        for (plot, [mean, min, max]) in series.plots.iter_mut().zip(bucket.values) {
            plot.mean.push(mean);
            plot.min.push(min);
            plot.max.push(max);
        }
    }
    series
}

/// The clause choosing `source`'s rows, by parameter `n`, or every
/// row.  Written for one or the other, not as "`?n` is NULL or matches",
/// which no index serves.  The parameter is bound whatever the table,
/// since SQLite refuses one a statement does not use, so a table
/// without sources gets a clause that is always true.
fn source_filter(table: Table, n: usize, source: Option<&Key>) -> String {
    let chosen = match (table.key(), source) {
        (Some(key), Some(_)) => format!("AND {key} = ?{n}"),
        (Some(_), None) => format!("AND ?{n} IS NULL"),
        (None, _) => format!("AND (?{n} IS NULL OR ?{n} IS NOT NULL)"),
    };
    match table.key() {
        Some(key) if table.by_id() => format!("{chosen} AND {key} NOT IN ({})", placeholders()),
        _ => chosen,
    }
}

/// Which end of a table [`extent_sql`] finds.
#[derive(Debug, Clone, Copy)]
enum Order {
    /// The earliest time.
    First,
    /// The latest.
    Last,
}

/// The first or last time of `table`, but 0.  Each end a query of its
/// own: SQLite reads `MIN` and `MAX` together by scanning every row,
/// one of them alone from the index.
fn extent_sql(table: Table, order: Order) -> String {
    let direction = match order {
        Order::First => "ASC",
        Order::Last => "DESC",
    };
    let time = table.time();
    format!(
        "SELECT {time} FROM {} WHERE {time} > 0 ORDER BY {time} {direction} LIMIT 1",
        table.name()
    )
}

/// Each name the column `key` of `table` holds, with its first and last
/// times.  Each a seek in the table's `(key, time)` index: a `GROUP BY`
/// reads every row, millions of a refclock's.
fn keys_sql(table: Table, key: &str) -> String {
    let time = table.time();
    let table = table.name();
    format!(
        "WITH RECURSIVE names(name) AS (
           SELECT MIN({key}) FROM {table}
           UNION ALL
           SELECT (SELECT MIN({key}) FROM {table} WHERE {key} > name)
           FROM names WHERE name IS NOT NULL)
         SELECT name,
                (SELECT {time} FROM {table} WHERE {key} = name ORDER BY {time} ASC LIMIT 1),
                (SELECT {time} FROM {table} WHERE {key} = name ORDER BY {time} DESC LIMIT 1)
         FROM names WHERE name IS NOT NULL ORDER BY name"
    )
}

/// The newest row of `table` for source `?1`: the text column `label`,
/// then [`Table::columns`].
fn latest_sql(table: Table, label: &str) -> String {
    format!(
        "SELECT {label}, {} FROM {} WHERE source_id = ?1 ORDER BY {} DESC LIMIT 1",
        table.columns().join(", "),
        table.name(),
        table.time()
    )
}

/// Spans of unix nanoseconds, oldest first, overlapping none: from
/// each of `starts` not within one already until the first of `ends`
/// after it or of `stopped`, sorted, at or after it, whichever is
/// first; none from a start with neither after it.
fn spans_between(mut starts: Vec<i64>, mut ends: Vec<i64>, stopped: &[i64]) -> Vec<(i64, i64)> {
    starts.sort_unstable();
    ends.sort_unstable();
    let mut spans: Vec<(i64, i64)> = Vec::new();
    for start in starts {
        if spans.last().is_some_and(|(_, end)| start <= *end) {
            continue;
        }
        let ended = ends.get(ends.partition_point(|end| *end <= start));
        let stop = stopped.get(stopped.partition_point(|end| *end < start));
        if let Some(end) = [ended, stop].into_iter().flatten().min() {
            spans.push((start, *end));
        }
    }
    spans
}

/// `spans`, unix nanoseconds, clipped to `window`: none empty or
/// outside it.
fn clipped(spans: impl IntoIterator<Item = (i64, i64)>, window: Window) -> Vec<(i64, i64)> {
    let (from, to, _) = window.stored();
    spans
        .into_iter()
        .filter(|(start, end)| end > start && *end > from && *start < to)
        .map(|(start, end)| (start.max(from), end.min(to)))
        .collect()
}

/// The shortest time unsynchronized that is one, in seconds:
/// chronyd reports a leap second in progress as unsynchronized
/// (`leap_in_progress`, chrony 4.8 `reference.c:1178`), a second at
/// the daemon's one-second polls, which is no loss of sync.
const SHORTEST_UNSYNCHRONIZED: f64 = 2.0;

/// The leap statuses but unsynchronized.
const SYNCHRONIZED: [Leap; 3] = [Leap::Normal, Leap::Insert, Leap::Delete];

/// When a `tracking` row at reference time 0 was written, until `?1`.
const UNSYNCHRONIZED_ROWS: &str = "SELECT at FROM tracking WHERE reference_time = 0 AND at <= ?1";

/// The first `tracking` row from `?1`, and its reference ID: the
/// daemon's first read after it started.
const FIRST_TRACKING_FROM: &str = "SELECT at, reference_id FROM tracking WHERE at >= ?1
     ORDER BY at LIMIT 1";

/// The first reference time after `?1`: the update that ended a time
/// unsynchronized found then.
const SYNCHRONIZED_AFTER: &str = "SELECT reference_time FROM tracking WHERE reference_time > ?1
     ORDER BY reference_time LIMIT 1";

/// The events of kind `?3` from `?1` to `?2`, and the last of kind `?2`
/// before `?1`.
const EVENTS_OF_KIND: &str =
    "SELECT at, detail FROM event WHERE at >= ?1 AND at <= ?2 AND kind = ?3
     ORDER BY at, rowid";
const EVENT_OF_KIND_BEFORE: &str = "SELECT at, detail FROM event WHERE at < ?1 AND kind = ?2
     ORDER BY at DESC, rowid DESC LIMIT 1";

/// The tables the daemon writes a row to by `at`, indexed by it, which
/// [`last_written_sql`] finds the latest of.
const WRITTEN: [&str; 5] = [
    "tracking",
    "source_stats",
    "ntp_sample",
    "selection",
    "event",
];

/// The latest `at` of [`WRITTEN`] from `?1` until before `?2`.
fn last_written_sql() -> String {
    let each: Vec<String> = WRITTEN
        .iter()
        .map(|table| format!("SELECT MAX(at) AS at FROM {table} WHERE at >= ?1 AND at < ?2"))
        .collect();
    format!("SELECT MAX(at) FROM ({})", each.join(" UNION ALL "))
}

/// Every source but placeholders, and whether removed, by the event
/// kinds `?1`, added, and `?2`, removed.
fn sources_sql() -> String {
    format!(
        "WITH listed AS (SELECT * FROM source WHERE id NOT IN ({}))
         SELECT id, address, mode, name, first_seen, last_seen,
             last_seen < (SELECT MAX(last_seen) FROM listed)
             OR COALESCE((SELECT kind FROM event
                 WHERE source_id = listed.id AND kind IN (?1, ?2)
                 ORDER BY at DESC, rowid DESC LIMIT 1) = ?2, 0) AS removed
         FROM listed
         ORDER BY removed, last_seen DESC, id",
        placeholders()
    )
}

/// `columns` of `table` from `?1` to `?2`, unix nanoseconds, in `?3`
/// buckets, for `source`, `?4`.
fn buckets_sql(table: Table, source: Option<&Key>, columns: &[Column]) -> String {
    let time = table.time();
    let aggregates: String = columns
        .iter()
        .map(|c| format!(", AVG({0}), MIN({0}), MAX({0})", c.name))
        .collect();
    let filter = source_filter(table, 4, source);
    format!(
        // Divided by the span plus one, so a row exactly at `to` falls
        // in the last bucket rather than one past it.
        "SELECT CAST(({time} - ?1) * ?3 / (?2 - ?1 + 1) AS INTEGER) AS bucket,
                AVG({time}), COUNT(*){aggregates}
         FROM {}
         WHERE {time} >= ?1 AND {time} <= ?2 {filter}
         GROUP BY bucket ORDER BY bucket",
        table.name()
    )
}

/// `column` of every source of `table` from `?1` to `?2` in `?3`
/// buckets.
fn overlay_sql(table: Table, column: &str) -> String {
    let time = table.time();
    format!(
        "SELECT source_id, CAST(({time} - ?1) * ?3 / (?2 - ?1 + 1) AS INTEGER) AS bucket,
                AVG({column}), AVG({time})
         FROM {}
         WHERE {time} >= ?1 AND {time} <= ?2 AND source_id NOT IN ({})
         GROUP BY source_id, bucket ORDER BY source_id, bucket",
        table.name(),
        placeholders()
    )
}

/// The newest `?4` values of `column` from `?1` to `?2`, for `source`,
/// `?3`.
fn values_sql(column: Column, source: Option<&Key>) -> String {
    let table = column.table;
    let time = table.time();
    let filter = source_filter(table, 3, source);
    format!(
        // A refclock's filtered sample has no raw offset: NULL, and not
        // a reading.
        "SELECT {column} FROM {table} WHERE {time} >= ?1 AND {time} <= ?2 {filter}
           AND {column} IS NOT NULL
         ORDER BY {time} DESC LIMIT ?4",
        column = column.name,
        table = table.name()
    )
}

/// The IDs of the sources that are placeholders for names not resolved
/// yet, which chronyc's `sources` leaves out without `-a`.  The daemon
/// once recorded them (`IPADDR_ID`, `ntp_sources.c`), as eight hex
/// digits, as a refclock's reference ID is, and now leaves them out
/// too; an older database's are left out of everything read here.  An
/// NTP source's address has a `.` or a `:`; theirs have neither.
fn placeholders() -> String {
    format!(
        "SELECT id FROM source WHERE mode <> '{}'
             AND instr(address, '.') = 0 AND instr(address, ':') = 0",
        text::mode(SourceMode::Refclock)
    )
}

/// `path` as the path of a `file:` URI: the characters a URI gives a
/// meaning to percent-encoded, the rest as they are.
fn uri_path(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| match c {
            '%' | '?' | '#' => format!("%{:02X}", u32::from(c)),
            c => c.to_string(),
        })
        .collect()
}

/// For each bucket of a sorted list, whether a gap precedes it: a hole
/// of more than [`GAP_BUCKETS`] buckets and more than [`GAP_SPACINGS`]
/// times the list's typical spacing.
fn gaps(buckets: &[i64]) -> Vec<bool> {
    let mut steps: Vec<i64> = buckets.windows(2).map(|w| w[1] - w[0]).collect();
    steps.sort_unstable();
    let typical = steps.get(steps.len() / 2).copied().unwrap_or(1);
    let limit = GAP_BUCKETS.max(typical * GAP_SPACINGS);
    buckets
        .iter()
        .enumerate()
        .map(|(n, bucket)| n > 0 && bucket - buckets[n - 1] > limit)
        .collect()
}

/// Unix nanoseconds as seconds.
fn seconds(stored: i64) -> f64 {
    stored as f64 / NANOSECONDS
}

fn seconds_f(stored: f64) -> f64 {
    stored / NANOSECONDS
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::path::PathBuf;
    use std::time::Duration;

    use chronymon::event::EventKind;

    use crate::timestamp::to_stored;
    use chronymon::units::Ppm;
    use chronymon::units::Seconds;
    use chronymon_control::report::Address;
    use chronymon_control::report::Leap;
    use chronymon_control::report::ReferenceId;
    use chronymon_control::report::SourceData;
    use chronymon_control::report::SourceMode;
    use chronymon_control::report::SourceState;
    use chronymon_control::report::SourceStats;
    use jiff::Timestamp;

    use super::*;
    use crate::chrony_log::Line;
    use crate::chrony_log::RefclockLine;
    use crate::chrony_log::TempcompLine;
    use crate::chrony_log::TrackingLine;
    use crate::writer::ChronydState;
    use crate::writer::Log;

    const START: i64 = 1_800_000_000;
    const NS: i64 = 1_000_000_000;

    /// A database in a fresh temporary file, removed after.
    struct Database {
        directory: PathBuf,
        log: Log,
    }

    impl Database {
        fn new(name: &str) -> Self {
            let directory = std::env::temp_dir()
                .join(format!("chronymon-reader-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&directory);
            std::fs::create_dir_all(&directory).expect("a directory");
            let log = Log::open(&directory.join("test.sqlite")).expect("a database");
            Self { directory, log }
        }

        /// A connection of its own, as an operator's `sqlite3`.
        fn log_connection(&self) -> Connection {
            Connection::open(self.directory.join("test.sqlite")).expect("a connection")
        }

        fn reader(&self) -> Reader {
            Reader::open(&self.directory.join("test.sqlite")).expect("a reader")
        }
    }

    impl Drop for Database {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    fn at(second: i64) -> Timestamp {
        Timestamp::new(START + second, 0).expect("in range")
    }

    /// chronyd's tracking after an update at `second`, its last offset
    /// its own, as every update's is.
    fn tracking(second: i64, frequency: f64) -> chronymon_control::report::Tracking {
        chronymon_control::report::Tracking {
            reference_id: ReferenceId(1),
            address: Address::Ip(IpAddr::from([192, 0, 2, 1])),
            stratum: 2,
            leap: Leap::Normal,
            reference_time: at(second),
            current_correction: Seconds::new(0.0),
            last_offset: Seconds::new(1e-6 + second as f64 * 1e-12),
            rms_offset: Seconds::new(1e-6),
            frequency: Ppm::new(frequency),
            residual_frequency: Ppm::new(0.0),
            skew: Ppm::new(0.01),
            root_delay: Seconds::new(0.01),
            root_dispersion: Seconds::new(0.001),
            last_update_interval: Seconds::new(1.0),
        }
    }

    fn sample(address: [u8; 4], offset: f64) -> SourceData {
        SourceData {
            address: Address::Ip(IpAddr::from(address)),
            poll: 6,
            stratum: 1,
            state: SourceState::Selected,
            mode: SourceMode::Client,
            reachability: 0o377,
            since_sample: Some(Duration::ZERO),
            original_latest_measurement: Seconds::new(offset),
            latest_measurement: Seconds::new(offset),
            latest_measurement_error: Seconds::new(1e-5),
        }
    }

    /// A source's regression.
    fn stats() -> SourceStats {
        SourceStats {
            reference_id: ReferenceId(1),
            address: Address::Ip(IpAddr::from(SERVER)),
            samples: 8,
            runs: 3,
            span: Duration::from_secs(512),
            standard_deviation: Seconds::new(1e-6),
            residual_frequency: Ppm::new(0.0),
            skew: Ppm::new(0.01),
            estimated_offset: Seconds::new(0.0),
            estimated_offset_error: Seconds::new(1e-6),
        }
    }

    /// A `tracking.log` line.
    fn logged(second: i64, frequency: f64) -> Line {
        Line::Tracking(TrackingLine {
            at: at(second),
            reference: "PPS".to_owned(),
            stratum: 1,
            frequency,
            skew: 0.01,
            offset: 1e-6,
            leap: 'N',
            combined_sources: 1,
            offset_sd: 1e-7,
            remaining_correction: 0.0,
            root_delay: 1e-9,
            root_dispersion: 1e-5,
            max_error: 1e-5,
        })
    }

    const SERVER: [u8; 4] = [192, 0, 2, 1];
    const OTHER: [u8; 4] = [192, 0, 2, 2];

    fn column(table: Table, name: &str) -> Column {
        table.column(name).expect("a column")
    }

    fn window(from: i64, to: i64, points: usize) -> Window {
        Window {
            from: (START + from) as f64,
            to: (START + to) as f64,
            points,
        }
    }

    #[test]
    fn reads_with_and_without_the_daemon() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-reader-closed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let log = Log::open(&path).expect("a database");
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        // The daemon running: its WAL is there.
        assert!(Path::new(&wal).exists());
        let reader = Reader::open(&path).expect("a reader");
        assert!(reader.status().expect("a read").is_none());
        drop(reader);
        // The daemon stopped: SQLite takes the WAL away on the last
        // close, and the reader must not make one.
        drop(log);
        assert!(!Path::new(&wal).exists());
        let reader = Reader::open(&path).expect("a reader");
        assert!(reader.status().expect("a read").is_none());
        assert!(!Path::new(&wal).exists());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_checkpoint_under_an_immutable_read_reads_again() {
        let directory = std::env::temp_dir().join(format!(
            "chronymon-reader-checkpoint-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        drop(Log::open(&path).expect("a database"));
        let attempts = std::cell::Cell::new(0);
        let polled = Reader::read(&path, |reader| {
            attempts.set(attempts.get() + 1);
            let before = reader.status()?.map(|s| s.polled_at);
            if attempts.get() == 1 {
                assert!(reader.immutable.is_some());
                // The daemon starts, polls and stops, checkpointing on
                // its close, while the read is under way.
                let mut log = Log::open(&path)?;
                log.write(|batch| batch.status(at(0), ChronydState::Up, None, None))?;
            }
            Ok::<_, Error>(before)
        })
        .expect("a read");
        assert_eq!(attempts.get(), 2);
        assert_eq!(polled, Some(START * NS));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_path_is_escaped_for_its_uri() {
        assert_eq!(
            uri_path(Path::new("/var/lib/a?b#c%d")),
            "/var/lib/a%3Fb%23c%25d"
        );
    }

    #[test]
    fn a_missing_database_is_not_created() {
        let path =
            std::env::temp_dir().join(format!("chronymon-missing-{}.sqlite", std::process::id()));
        assert!(Reader::open(&path).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn the_log_fills_where_the_daemon_was_not_recording() {
        let mut db = Database::new("filled");
        db.log
            .write(|batch| {
                // The protocol for the first 50 s, the log from 40 s on:
                // they overlap, and only the protocol is drawn there.
                batch.event(at(0), EventKind::DaemonStart, None, None)?;
                batch.event(at(49), EventKind::DaemonStop, None, None)?;
                for second in 0..50 {
                    batch.tracking(at(second), &tracking(second, 1.0))?;
                }
                for second in 40..100 {
                    batch.log_line(&logged(second, 2.0))?;
                }
                Ok(())
            })
            .expect("written");
        let series = db
            .reader()
            .filled(
                Table::Tracking,
                &[column(Table::Tracking, "frequency")],
                Table::LogTracking,
                &[column(Table::LogTracking, "frequency")],
                window(0, 99, 100),
            )
            .expect("a series");
        let [reported, logged] = [&series.plots[0], &series.plots[1]];
        assert_eq!((reported.table, logged.table), ("tracking", "log_tracking"));
        assert_eq!(series.at.len(), 100);
        assert!(reported.mean[..50].iter().all(|v| *v == Some(1.0)));
        assert!(reported.mean[50..].iter().all(Option::is_none));
        assert!(logged.mean[..50].iter().all(Option::is_none));
        assert!(logged.mean[50..].iter().all(|v| *v == Some(2.0)));
    }

    #[test]
    fn a_long_update_interval_spans_and_is_not_filled() {
        // chronyd's log every 16 s throughout; the daemon recording from
        // 1200 s to 2400 s and from 3000 s, a clock update every 16 s
        // and then, from 1800 s, every 65 s, a row only for each.  At
        // 10 s a bucket, most buckets of a run then have no row, and the
        // log has lines in many of them.
        let runs = [(1200, 2400), (3000, 3600)];
        let updates: Vec<i64> = (1200..1800)
            .step_by(16)
            .chain((1800..2400).step_by(65))
            .chain((3000..3600).step_by(65))
            .collect();
        let mut db = Database::new("interval");
        db.log
            .write(|batch| {
                for second in (0..3600).step_by(16) {
                    batch.log_line(&logged(second, 2.0))?;
                }
                for (start, stop) in runs {
                    batch.event(at(start), EventKind::DaemonStart, None, None)?;
                    batch.event(at(stop), EventKind::DaemonStop, None, None)?;
                }
                for second in &updates {
                    batch.tracking(at(second + 1), &tracking(*second, 1.0))?;
                }
                Ok(())
            })
            .expect("written");
        let series = db
            .reader()
            .filled(
                Table::Tracking,
                &[column(Table::Tracking, "frequency")],
                Table::LogTracking,
                &[column(Table::LogTracking, "frequency")],
                window(0, 3599, 360),
            )
            .expect("a series");
        let [reported, logged] = [&series.plots[0], &series.plots[1]];
        let recorded = |t: f64| {
            runs.iter()
                .any(|(start, stop)| ((START + start) as f64..=(START + stop) as f64).contains(&t))
        };
        // The log only where the daemon was not recording.
        let shown: Vec<f64> = series
            .at
            .iter()
            .zip(&logged.mean)
            .filter(|(_, v)| v.is_some())
            .map(|(t, _)| *t)
            .collect();
        assert!(!shown.is_empty());
        assert!(shown.iter().all(|t| !recorded(*t)), "{shown:?}");
        // Every update, and in no bucket both.
        assert_eq!(reported.mean.iter().flatten().count(), updates.len());
        assert!(
            reported
                .mean
                .iter()
                .zip(&logged.mean)
                .all(|(r, l)| r.is_none() || l.is_none())
        );
        // The protocol's line breaks once, between its last update before
        // the stop and its first after, and spans every bucket of a run
        // without a row, at either update interval; the log's breaks
        // once, around the first run.
        let between = |gaps: &[usize], after: i64, before: i64| {
            gaps.len() == 1
                && ((START + after) as f64..(START + before) as f64).contains(&series.at[gaps[0]])
        };
        assert!(between(&reported.gaps, 2385, 3000), "{:?}", reported.gaps);
        assert!(between(&logged.gaps, 1184, 2416), "{:?}", logged.gaps);
    }

    #[test]
    fn recording_is_running_with_chronyd_up() {
        let mut db = Database::new("recording");
        db.log
            .write(|batch| {
                batch.event(at(0), EventKind::DaemonStart, None, None)?;
                batch.event(at(100), EventKind::ChronydDown, None, None)?;
                batch.event(at(200), EventKind::ChronydUp, None, None)?;
                batch.tracking(at(250), &tracking(249, 1.0))?;
                // A regression after the last update.
                let id = batch.source(
                    at(0),
                    sample(SERVER, 0.0).address,
                    ReferenceId(1),
                    SourceMode::Client,
                    None,
                )?;
                batch.source_stats(at(300), id, &stats())?;
                // Killed after 300 s, started again at 400 s.
                batch.event(at(400), EventKind::DaemonCrash, None, None)?;
                batch.event(at(400), EventKind::DaemonStart, None, None)?;
                // A log it could not read is not chronyd down.
                batch.event(at(450), EventKind::Unsupported, None, None)?;
                batch.event(at(500), EventKind::DaemonStop, None, None)?;
                // Started with chronyd down, which comes up later.
                batch.event(at(600), EventKind::DaemonStart, None, None)?;
                batch.event(at(600), EventKind::ChronydDown, None, None)?;
                batch.event(at(650), EventKind::ChronydUp, None, None)?;
                batch.status(at(700), ChronydState::Up, None, Some(42))?;
                Ok(())
            })
            .expect("written");
        let spans = [(0, 100), (200, 300), (400, 500), (650, 700)]
            .map(|(start, end)| ((START + start) * NS, (START + end) * NS));
        assert_eq!(db.reader().recording().expect("spans").spans, spans);
        // With no daemon ever, never.
        let only_logs = Database::new("only-logs");
        assert!(
            only_logs
                .reader()
                .recording()
                .expect("spans")
                .spans
                .is_empty()
        );
    }

    /// tempcomp.log's line at `second`, its compensation `compensation`.
    fn reading(second: i64, compensation: f64) -> Line {
        Line::Tempcomp(TempcompLine {
            at: at(second),
            temperature: 40_000.0 + second as f64,
            compensation,
        })
    }

    /// refclock.log's raw line for `reference` at `second`, a pulse or
    /// not.
    fn raw(reference: &str, second: i64, pulse: bool) -> Line {
        Line::Refclock(RefclockLine {
            at: at(second),
            reference: reference.to_owned(),
            driver_polls: Some(1),
            leap: 'N',
            pulse: Some(pulse),
            raw_offset: Some(0.0),
            cooked_offset: 0.0,
            dispersion: 1e-6,
        })
    }

    /// The clock's own frequency from chronyd's `frequency` and the
    /// compensation `compensation` in it.
    fn own(frequency: f64, compensation: f64) -> f64 {
        frequency * (1.0 - compensation * 1e-6) - compensation
    }

    #[test]
    fn tempcomp_readings_row_by_row_each_update_said_pps_or_not() {
        let mut db = Database::new("tempcomp-readings");
        db.log
            .write(|batch| {
                // The daemon recording for the first 50 s, an NTP server
                // its reference; the log from 40 s on, a PPS's.
                batch.event(at(0), EventKind::DaemonStart, None, None)?;
                batch.event(at(49), EventKind::DaemonStop, None, None)?;
                for second in 0..50 {
                    batch.tracking(at(second), &tracking(second, 1.0))?;
                }
                for second in 40..100 {
                    batch.log_line(&logged(second, 2.0))?;
                }
                for second in (0..100).step_by(10) {
                    batch.log_line(&reading(second, 0.1))?;
                    batch.log_line(&raw("PPS", second, true))?;
                    batch.log_line(&raw("NMEA", second, false))?;
                }
                Ok(())
            })
            .expect("written");
        let reader = db.reader();
        let (from, to) = (START as f64, (START + 99) as f64);
        let read = reader
            .tempcomp_readings(from, to, 1000, 1000)
            .expect("a read");
        assert_eq!(read.temperature.stride, 1);
        assert_eq!(read.temperature.rows.len(), 10);
        assert_eq!(read.temperature.rows[3].temperature, 40_030.0);
        assert_eq!(read.temperature.rows[3].at, (START + 30) as f64);
        let updates = &read.updates.rows;
        // The first two, within a second of the first reading, fuzzed,
        // not known to follow it.
        assert_eq!(updates.len(), 98);
        assert!(updates.windows(2).all(|w| w[0].at < w[1].at));
        // The protocol's, an NTP server's, where the log has none; then
        // the log's, the PPS's: none twice.
        assert!(
            updates[..38]
                .iter()
                .all(|u| u.frequency == own(1.0, 0.1) && !u.pps)
        );
        assert!(
            updates[38..]
                .iter()
                .all(|u| u.frequency == own(2.0, 0.1) && u.pps)
        );
        // Kept to about a limit, every so many; the temperatures too,
        // their compensations all still read.
        let read = reader.tempcomp_readings(from, to, 4, 30).expect("a read");
        assert_eq!(read.updates.stride, 4);
        assert_eq!(read.updates.rows.len(), 24);
        assert_eq!(read.temperature.stride, 3);
        assert_eq!(read.temperature.rows.len(), 4);
    }

    #[test]
    fn tempcomp_readings_take_out_the_compensation_in_force() {
        let mut db = Database::new("tempcomp-in-force");
        db.log
            .write(|batch| {
                // Logged updates, a reading each 10 s, its compensation
                // its second's tenth of a ppm: one each second from 0 to
                // 29, each in the same second as a reading or after one.
                for second in (0..30).step_by(10) {
                    batch.log_line(&reading(second, second as f64 / 100.0))?;
                }
                for second in 1..30 {
                    batch.log_line(&logged(second, 5.0))?;
                }
                Ok(())
            })
            .expect("written");
        let read = db
            .reader()
            .tempcomp_readings(START as f64, (START + 29) as f64, 1000, 1000)
            .expect("a read");
        let seconds: Vec<i64> = read
            .updates
            .rows
            .iter()
            .map(|u| u.at as i64 - START)
            .collect();
        // Those in a changing reading's second are left out: which came
        // first is not known.
        assert_eq!(
            seconds,
            [
                (1..10).collect::<Vec<_>>(),
                (11..20).collect(),
                (21..30).collect()
            ]
            .concat()
        );
        for update in &read.updates.rows {
            let second = update.at as i64 - START;
            assert_eq!(
                update.frequency,
                own(5.0, (second / 10 * 10) as f64 / 100.0)
            );
        }
    }

    #[test]
    fn tempcomp_readings_say_pps_by_the_latest_raw_sample_and_not_an_ntp_server() {
        let mut db = Database::new("tempcomp-pps");
        // An NTP server whose address, as a reference ID, reads "PPS1".
        let server = u32::from_be_bytes(*b"PPS1");
        db.log
            .write(|batch| {
                batch.event(at(0), EventKind::DaemonStart, None, None)?;
                batch.event(at(39), EventKind::DaemonStop, None, None)?;
                batch.log_line(&reading(-5, 0.0))?;
                for second in 0..40 {
                    // The refclock pulses for 25 s, then gives none.
                    batch.log_line(&raw("PPS1", second, second < 25))?;
                }
                for second in 0..40 {
                    // The server the reference for 10 s, then the refclock.
                    let address = if second < 10 {
                        Address::Ip(IpAddr::from(server.to_be_bytes()))
                    } else {
                        Address::ReferenceId(server)
                    };
                    batch.tracking(
                        at(second),
                        &chronymon_control::report::Tracking {
                            reference_id: ReferenceId(server),
                            address,
                            ..tracking(second, 1.0)
                        },
                    )?;
                }
                Ok(())
            })
            .expect("written");
        let read = db
            .reader()
            .tempcomp_readings(START as f64, (START + 39) as f64, 1000, 1000)
            .expect("a read");
        let pps: Vec<bool> = read.updates.rows.iter().map(|u| u.pps).collect();
        // The server's never, though its ID reads as the refclock's name;
        // the refclock's while it pulses, and not after.
        let expected: Vec<bool> = (0..40).map(|second| (10..25).contains(&second)).collect();
        assert_eq!(pps, expected);
    }

    #[test]
    fn a_pulse_steers_until_the_next_sample_or_it_goes_stale() {
        let mut db = Database::new("pulse-spans");
        db.log
            .write(|batch| {
                // Before the range, too long before to count.
                batch.log_line(&raw("PPS", -700, true))?;
                for second in [0, 10] {
                    batch.log_line(&raw("PPS", second, true))?;
                }
                batch.log_line(&raw("PPS", 20, false))?;
                batch.log_line(&raw("PPS", 30, true))?;
                Ok(())
            })
            .expect("written");
        let reader = db.reader();
        let nanoseconds = |second: i64| (START + second) * SECOND;
        let mut pulses = Pulses::new(true);
        let pulsed =
            |pulses: &mut Pulses, at: i64| pulses.pulsed(&reader, "PPS", at).expect("read");
        assert!(!pulsed(&mut pulses, nanoseconds(-1)));
        assert!(pulsed(&mut pulses, nanoseconds(0)));
        assert!(pulsed(&mut pulses, nanoseconds(20) - 1));
        assert!(!pulsed(&mut pulses, nanoseconds(20)));
        assert!(!pulsed(&mut pulses, nanoseconds(30) - 1));
        assert!(pulsed(&mut pulses, nanoseconds(30)));
        assert!(pulsed(&mut pulses, nanoseconds(30) + PPS_FRESH));
        assert!(!pulsed(&mut pulses, nanoseconds(30) + PPS_FRESH + 1));
        assert!(!pulsed(&mut pulses, nanoseconds(40) + PPS_FRESH));
        // Asked again earlier, and each asked afresh: the same.
        assert!(pulsed(&mut pulses, nanoseconds(5)));
        for (second, steering) in [(-1, false), (0, true), (15, true), (25, false), (35, true)] {
            assert_eq!(
                pulsed(&mut Pulses::new(true), nanoseconds(second)),
                steering,
                "{second}"
            );
        }
        assert!(
            !Pulses::new(false)
                .pulsed(&reader, "PPS", nanoseconds(0))
                .expect("read")
        );
    }

    /// tracking.log's line at `second` of chronyd's frequency
    /// `frequency`, at stratum `stratum`: 0 for its losing its reference.
    fn logged_at(second: i64, frequency: f64, stratum: u8) -> Line {
        match logged(second, frequency) {
            Line::Tracking(line) => Line::Tracking(TrackingLine { stratum, ..line }),
            line => line,
        }
    }

    /// The updates `tempcomp_readings` gives of `db` over the first
    /// `seconds`: each its second and the clock's own frequency.
    fn updates_of(db: &Database, seconds: i64) -> Vec<(i64, f64)> {
        db.reader()
            .tempcomp_readings(START as f64, (START + seconds) as f64, 1000, 1000)
            .expect("a read")
            .updates
            .rows
            .iter()
            .map(|u| (u.at as i64 - START, u.frequency))
            .collect()
    }

    #[test]
    fn an_update_read_late_and_logged_is_the_logs_once_at_its_compensation() {
        let mut db = Database::new("tempcomp-late");
        db.log
            .write(|batch| {
                for (second, compensation) in [(0, 0.0), (20, 0.2), (30, 0.3), (40, 0.4)] {
                    batch.log_line(&reading(second, compensation))?;
                }
                // Its sample at 15, made at 25, the daemon down until 41.
                batch.log_line(&logged(25, 5.0))?;
                batch.tracking(at(41), &tracking(15, 5.0))?;
                Ok(())
            })
            .expect("written");
        assert_eq!(updates_of(&db, 45), [(25, own(5.0, 0.2))]);
    }

    #[test]
    fn an_update_not_logged_whose_compensation_may_have_changed_is_left_out() {
        let mut db = Database::new("tempcomp-unlogged");
        db.log
            .write(|batch| {
                for (second, compensation) in [(0, 0.0), (20, 0.2)] {
                    batch.log_line(&reading(second, compensation))?;
                }
                // Made between 10 and 30: before the reading at 20 or after.
                batch.tracking(at(30), &tracking(10, 5.0))?;
                // Made between 22 and 24: after it.
                batch.tracking(at(24), &tracking(23, 6.0))?;
                Ok(())
            })
            .expect("written");
        assert_eq!(updates_of(&db, 30), [(23, own(6.0, 0.2))]);
    }

    #[test]
    fn an_update_not_logged_is_made_after_the_poll_before_it() {
        let mut db = Database::new("tempcomp-poll-before");
        db.log
            .write(|batch| {
                batch.event(at(0), EventKind::DaemonStart, None, None)?;
                batch.poll_interval(at(0), 1.0)?;
                for (second, compensation) in [(0, 0.0), (20, 0.2)] {
                    batch.log_line(&reading(second, compensation))?;
                }
                // Its sample at 10, seen at 30 by a daemon polling every
                // second: made after 28, after the reading at 20.
                batch.tracking(at(30), &tracking(10, 5.0))?;
                Ok(())
            })
            .expect("written");
        assert_eq!(updates_of(&db, 30), [(10, own(5.0, 0.2))]);
    }

    #[test]
    fn the_local_reference_and_losing_the_reference_are_no_updates() {
        let mut db = Database::new("tempcomp-local");
        db.log
            .write(|batch| {
                batch.log_line(&reading(0, 0.1))?;
                for second in 5..15 {
                    batch.tracking(
                        at(second),
                        &chronymon_control::report::Tracking {
                            reference_id: ReferenceId::LOCAL,
                            ..tracking(5, 1.0)
                        },
                    )?;
                }
                batch.log_line(&logged_at(20, 2.0, 0))?;
                batch.log_line(&logged_at(25, 3.0, 1))?;
                Ok(())
            })
            .expect("written");
        assert_eq!(updates_of(&db, 30), [(25, own(3.0, 0.1))]);
    }

    #[test]
    fn reads_a_log_table_by_its_names() {
        let mut db = Database::new("logs");
        db.log
            .write(|batch| {
                for second in 0..20 {
                    for (reference, raw) in [("PPS", Some(-15.0)), ("NMEA", None)] {
                        batch.log_line(&Line::Refclock(RefclockLine {
                            at: at(second),
                            reference: reference.to_owned(),
                            driver_polls: Some(1),
                            leap: 'N',
                            pulse: Some(true),
                            raw_offset: raw,
                            cooked_offset: second as f64 * 1e-9,
                            dispersion: 1e-6,
                        }))?;
                    }
                }
                Ok(())
            })
            .expect("written");
        let reader = db.reader();
        let names: Vec<(String, f64, f64)> = reader
            .keys(Table::RefclockSample)
            .expect("keys")
            .into_iter()
            .map(|n| (n.name, n.first, n.last))
            .collect();
        let span = |name: &str| (name.to_owned(), START as f64, (START + 19) as f64);
        assert_eq!(names, [span("NMEA"), span("PPS")]);
        assert!(reader.keys(Table::SourceSample).expect("keys").is_empty());
        let pps = Key::Name("PPS".to_owned());
        let cooked = column(Table::RefclockSample, "cooked_offset");
        let series = reader
            .series(
                Table::RefclockSample,
                Some(&pps),
                &[cooked],
                window(0, 19, 20),
            )
            .expect("a series");
        assert_eq!(series.at.len(), 20);
        // Its rows only, not NMEA's beside them; and within the window.
        assert_eq!(series.rows, 20);
        let early = reader
            .series(
                Table::RefclockSample,
                Some(&pps),
                &[cooked],
                window(0, 9, 5),
            )
            .expect("a series");
        assert_eq!(early.rows, 10);
        // NMEA's raw offsets are NULL, filtered samples; none is a reading.
        let raw = column(Table::RefclockSample, "raw_offset");
        let nmea = Key::Name("NMEA".to_owned());
        let (values, _) = reader
            .values(raw, Some(&nmea), START as f64, (START + 19) as f64, 100)
            .expect("values");
        assert!(values.is_empty());
        let (values, _) = reader
            .values(raw, Some(&pps), START as f64, (START + 19) as f64, 100)
            .expect("values");
        assert_eq!(values.len(), 20);
    }

    #[test]
    fn a_window_past_the_representable_is_clamped() {
        let far = Window {
            from: 0.0,
            to: 1e10,
            points: 16,
        };
        let (from, to, _) = far.stored();
        assert_eq!(from, 0);
        assert!(
            to.checked_sub(from)
                .and_then(|span| span.checked_add(1))
                .is_some()
        );
    }

    #[test]
    fn a_table_the_database_predates_is_empty() {
        let db = Database::new("older");
        let reader = db.reader();
        let connection = Connection::open(db.directory.join("test.sqlite")).expect("a connection");
        connection
            .execute_batch("DROP TABLE refclock_sample")
            .expect("dropped");
        assert!(reader.keys(Table::RefclockSample).expect("keys").is_empty());
        assert_eq!(
            reader.extent(Table::RefclockSample).expect("an extent"),
            None
        );
        let cooked = column(Table::RefclockSample, "cooked_offset");
        let series = reader
            .series(Table::RefclockSample, None, &[cooked], window(0, 10, 16))
            .expect("a series");
        assert!(series.at.is_empty());
    }

    #[test]
    fn only_listed_columns() {
        assert!(Table::Tracking.column("frequency").is_some());
        assert!(
            Table::Tracking
                .column("frequency; DROP TABLE event")
                .is_none()
        );
        assert!(Table::Tracking.column("offset").is_none());
        for table in Table::ALL {
            assert_eq!(Table::from_name(table.name()), Some(table));
        }
    }

    #[test]
    fn buckets_and_breaks_at_gaps() {
        let mut db = Database::new("series");
        db.log
            .write(|batch| {
                // An update a second for 100 s, then 100 s of the daemon
                // stopped, then 100 more.
                batch.event(at(0), EventKind::DaemonStart, None, None)?;
                batch.event(at(100), EventKind::DaemonStop, None, None)?;
                batch.event(at(200), EventKind::DaemonStart, None, None)?;
                for second in (0..100).chain(200..300) {
                    batch.tracking(at(second), &tracking(second, second as f64))?;
                }
                Ok(())
            })
            .expect("written");
        let reader = db.reader();
        let frequency = column(Table::Tracking, "frequency");
        let series = reader
            .series(Table::Tracking, None, &[frequency], window(0, 299, 30))
            .expect("a series");
        let plot = &series.plots[0];
        assert_eq!(plot.column, "frequency");
        assert_eq!(series.at.len(), plot.mean.len());
        // Ten buckets either side, and one break between.
        assert_eq!(series.at.len(), 21);
        assert_eq!(plot.mean.iter().filter(|v| v.is_none()).count(), 1);
        assert_eq!(plot.gaps, [10]);
        assert_eq!(plot.min[0], Some(0.0));
        assert_eq!(plot.max[0], Some(9.0));
        assert_eq!(plot.mean[0], Some(4.5));
        let (values, more) = reader
            .values(frequency, None, START as f64, (START + 99) as f64, 50)
            .expect("values");
        assert!(more);
        assert_eq!(values.len(), 50);
        assert_eq!((values[0], values[49]), (50.0, 99.0));
        assert_eq!(
            reader.extent(Table::Tracking).expect("an extent"),
            Some((START as f64, (START + 299) as f64))
        );
        let latest = reader.latest_tracking().expect("a read").expect("a row");
        assert_eq!(latest.reference_time, (START + 299) * NS);
        assert!(latest.values.contains(&("frequency", 299.0)));
    }

    #[test]
    fn sparse_samples_are_not_gaps() {
        let mut db = Database::new("sparse");
        db.log
            .write(|batch| {
                let id = batch.source(
                    at(0),
                    sample(SERVER, 0.0).address,
                    ReferenceId(1),
                    SourceMode::Client,
                    Some("ntp.example"),
                )?;
                // A sample every 64 s for an hour.
                for n in 0..57 {
                    batch.source_sample(at(n * 64), id, &sample(SERVER, n as f64 * 1e-6))?;
                }
                Ok(())
            })
            .expect("written");
        let reader = db.reader();
        let offset = column(Table::SourceSample, "latest_measurement");
        let series = reader
            .series(
                Table::SourceSample,
                Some(&Key::Id(1)),
                &[offset],
                window(0, 3600, 1500),
            )
            .expect("a series");
        assert_eq!(series.at.len(), 57);
        assert!(series.plots[0].mean.iter().all(Option::is_some));
        let other = reader
            .series(
                Table::SourceSample,
                Some(&Key::Id(2)),
                &[offset],
                window(0, 3600, 1500),
            )
            .expect("a series");
        assert!(other.at.is_empty());
    }

    #[test]
    fn overlays_sources_on_one_grid() {
        let mut db = Database::new("overlay");
        db.log
            .write(|batch| {
                let a = batch.source(
                    at(0),
                    Address::Ip(IpAddr::from(SERVER)),
                    ReferenceId(1),
                    SourceMode::Client,
                    None,
                )?;
                let b = batch.source(
                    at(0),
                    Address::Ip(IpAddr::from(OTHER)),
                    ReferenceId(2),
                    SourceMode::Client,
                    None,
                )?;
                for n in 0..10 {
                    batch.source_sample(at(n * 10), a, &sample(SERVER, 1.0))?;
                    batch.source_sample(at(n * 10 + 5), b, &sample(OTHER, 2.0))?;
                }
                // One more of `a` after the daemon was stopped: a gap in
                // its line alone.
                batch.event(at(0), EventKind::DaemonStart, None, None)?;
                batch.event(at(100), EventKind::DaemonStop, None, None)?;
                batch.event(at(185), EventKind::DaemonStart, None, None)?;
                batch.source_sample(at(190), a, &sample(SERVER, 1.0))?;
                Ok(())
            })
            .expect("written");
        let overlay = db
            .reader()
            .overlay(
                column(Table::SourceSample, "latest_measurement"),
                window(0, 199, 200),
            )
            .expect("an overlay");
        assert_eq!(overlay.lines.len(), 2);
        // Each source's ten, `a`'s last, and the bucket marking its gap.
        assert_eq!(overlay.at.len(), 22);
        for line in &overlay.lines {
            assert_eq!(line.mean.len(), overlay.at.len());
        }
        let [a, b] = [&overlay.lines[0], &overlay.lines[1]];
        assert_eq!(a.mean.iter().filter(|v| v.is_some()).count(), 11);
        assert_eq!(b.mean.iter().filter(|v| v.is_some()).count(), 10);
        assert_eq!(a.gaps.len(), 1);
        assert!(a.mean[a.gaps[0]].is_none());
        assert!(b.gaps.is_empty());
    }

    #[test]
    fn chronyd_answering_again_is_a_start_only_without_its_pid() {
        let mut db = Database::new("starts");
        let status = |db: &mut Database, pid| {
            db.log
                .write(|batch| batch.status(at(30), ChronydState::Up, None, pid))
                .expect("written");
        };
        db.log
            .write(|batch| {
                batch.event(at(10), EventKind::Boot, None, None)?;
                batch.event(at(20), EventKind::ChronydDown, None, None)?;
                batch.event(at(25), EventKind::ChronydUp, None, None)?;
                batch.event(at(30), EventKind::ChronydRestart, None, Some("pid 1 to 2"))
            })
            .expect("written");
        let starts = |db: &Database| {
            db.reader()
                .chronyd_starts(START as f64, (START + 60) as f64)
                .expect("starts")
        };
        let stored = |second: i64| (START + second) * 1_000_000_000;
        status(&mut db, None);
        assert_eq!(starts(&db), [stored(10), stored(25), stored(30)]);
        status(&mut db, Some(2));
        assert_eq!(starts(&db), [stored(10), stored(30)]);
    }

    #[test]
    fn reads_sources_status_and_events() {
        let mut db = Database::new("sources");
        db.log
            .write(|batch| {
                batch.status(at(5), ChronydState::Up, None, Some(42))?;
                let id = batch.source(
                    at(0),
                    sample(SERVER, 0.0).address,
                    ReferenceId(1),
                    SourceMode::Client,
                    Some("ntp.example"),
                )?;
                batch.source_sample(at(0), id, &sample(SERVER, 1e-6))?;
                batch.source_sample(at(64), id, &sample(SERVER, 2e-6))?;
                for second in 0..5 {
                    batch.event(at(second), EventKind::Step, None, Some("detail"))?;
                }
                Ok(())
            })
            .expect("written");
        let reader = db.reader();
        let status = reader.status().expect("a read").expect("a status");
        assert_eq!(status.state, "up");
        assert_eq!(status.chronyd_pid, Some(42));
        let sources = reader.sources().expect("sources");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].name.as_deref(), Some("ntp.example"));
        assert!(!sources[0].removed);
        let (state, values) = sources[0].report.clone().expect("a report");
        assert_eq!(state, "selected");
        assert!(values.contains(&("latest_measurement", 2e-6)));
        assert!(sources[0].stats.is_none());
        let events = reader
            .events(START as f64, (START + 10) as f64, 3)
            .expect("events");
        assert_eq!(
            events.iter().map(|e| e.at).collect::<Vec<_>>(),
            [2, 3, 4].map(|s| (START + s) * NS)
        );
    }

    #[test]
    fn reads_the_refclock_locks_last_written() {
        let mut db = Database::new("locks");
        assert_eq!(db.reader().refclock_locks().expect("locks"), []);
        let lock = RefclockLock {
            refclock: ReferenceId(u32::from_be_bytes(*b"PPS\0")),
            locked_to: ReferenceId(u32::from_be_bytes(*b"NMEA")),
        };
        db.log
            .write(|batch| batch.refclock_locks(&[lock]))
            .expect("written");
        assert_eq!(db.reader().refclock_locks().expect("locks"), [lock]);
        assert_eq!(lock.to_string(), "PPS locked to NMEA");
        db.log
            .write(|batch| batch.refclock_locks(&[]))
            .expect("written");
        assert_eq!(db.reader().refclock_locks().expect("locks"), []);
    }

    #[test]
    fn reads_the_last_configuration_error() {
        let mut db = Database::new("config-error");
        assert_eq!(db.reader().chrony_config_error().expect("read"), None);
        db.log
            .write(|batch| batch.chrony_config_error(Some("chrony.conf: denied")))
            .expect("written");
        assert_eq!(
            db.reader().chrony_config_error().expect("read").as_deref(),
            Some("chrony.conf: denied")
        );
        db.log
            .write(|batch| batch.chrony_config_error(None))
            .expect("written");
        assert_eq!(db.reader().chrony_config_error().expect("read"), None);
    }

    #[test]
    fn reads_the_latest_runs_poll_interval() {
        let mut db = Database::new("poll-interval");
        assert_eq!(db.reader().poll_interval().expect("read"), None);
        let at = |second: i64| Timestamp::new(1_800_000_000 + second, 0).expect("in range");
        db.log
            .write(|batch| {
                batch.poll_interval(at(0), 1.0)?;
                batch.poll_interval(at(10), 20.0)
            })
            .expect("written");
        assert_eq!(db.reader().poll_interval().expect("read"), Some(20.0));
    }

    #[test]
    fn reads_the_commit_interval() {
        let mut db = Database::new("commit-interval");
        assert_eq!(db.reader().commit_interval().expect("read"), None);
        db.log
            .write(|batch| batch.commit_interval(30.0))
            .expect("written");
        assert_eq!(db.reader().commit_interval().expect("read"), Some(30.0));
    }

    #[test]
    fn records_the_tempcomp_line_and_journals_a_change() {
        let mut db = Database::new("tempcomp");
        assert_eq!(db.reader().tempcomp().expect("read"), None);
        let line = |sensor: &str, rest: &str| Tempcomp {
            sensor: sensor.to_owned(),
            interval: "30".to_owned(),
            rest: rest.to_owned(),
        };
        let hwmon2 = "/sys/class/hwmon/hwmon2/temp1_input";
        let null = line(hwmon2, "0 0 0 0");
        let fitted = line(hwmon2, "41000 0 -8.7e-5 0");
        let other = line("/sys/class/hwmon/hwmon1/temp1_input", "0 0 0 0");
        let changes = |db: &mut Database| {
            db.reader()
                .events(0.0, f64::MAX, 100)
                .expect("events")
                .into_iter()
                .filter(|e| e.kind == "tempcomp_changed")
                .filter_map(|e| e.detail)
                .collect::<Vec<_>>()
        };
        let write = |db: &mut Database, second: i64, t: Option<&Tempcomp>| {
            db.log
                .write(|batch| batch.tempcomp(at(second), t))
                .expect("written");
        };
        // The first seen is no change, but the readings start then; read
        // again, nothing.
        write(&mut db, 0, Some(&null));
        write(&mut db, 1, Some(&null));
        assert_eq!(db.reader().tempcomp().expect("read"), Some(null.clone()));
        assert!(changes(&mut db).is_empty());
        assert_eq!(
            db.reader().tempcomp_since().expect("read"),
            Some(to_stored(at(0)).expect("in range"))
        );
        // New coefficients: a change, the sensor the same.
        write(&mut db, 2, Some(&fitted));
        assert_eq!(
            changes(&mut db),
            [format!(
                "{hwmon2} 30 0 0 0 0 to {hwmon2} 30 41000 0 -8.7e-5 0"
            )]
        );
        assert_eq!(
            db.reader().tempcomp_since().expect("read"),
            Some(to_stored(at(0)).expect("in range"))
        );
        // Another sensor: the readings start again.
        write(&mut db, 3, Some(&other));
        assert_eq!(
            db.reader().tempcomp_since().expect("read"),
            Some(to_stored(at(3)).expect("in range"))
        );
        write(&mut db, 4, None);
        assert_eq!(changes(&mut db).len(), 3);
        assert_eq!(db.reader().tempcomp().expect("read"), None);
        // Forgotten, the configuration not read: then the next is the
        // first again, no change, the readings started again.
        write(&mut db, 5, Some(&other));
        db.log
            .write(|batch| batch.forget_tempcomp())
            .expect("written");
        assert_eq!(db.reader().tempcomp().expect("read"), None);
        write(&mut db, 6, Some(&null));
        assert_eq!(changes(&mut db).len(), 4);
        assert_eq!(
            db.reader().tempcomp_since().expect("read"),
            Some(to_stored(at(6)).expect("in range"))
        );
    }

    #[test]
    fn reads_the_troubles_last_recorded() {
        let mut db = Database::new("troubles");
        assert_eq!(db.reader().troubles().expect("read"), []);
        let troubles = [
            Trouble {
                kind: EventKind::GpsdDown,
                owner: "gpsd".to_owned(),
            },
            Trouble {
                kind: EventKind::PpsLost,
                owner: "ptp2:0".to_owned(),
            },
        ];
        db.log
            .write(|batch| batch.troubles(&troubles))
            .expect("written");
        assert_eq!(db.reader().troubles().expect("read"), troubles);
        db.log.write(|batch| batch.troubles(&[])).expect("written");
        assert_eq!(db.reader().troubles().expect("read"), []);
    }

    #[test]
    fn the_latest_report_and_removed_sources() {
        let mut db = Database::new("report");
        let pps = Address::ReferenceId(u32::from_be_bytes(*b"PPS\0"));
        let (refclock, server, gone) = db
            .log
            .write(|batch| {
                let source =
                    |at, address, mode| batch.source(at, address, ReferenceId(1), mode, None);
                let gone = source(at(0), sample(OTHER, 0.0).address, SourceMode::Client)?;
                let refclock = source(at(64), pps, SourceMode::Refclock)?;
                let server = source(at(64), sample(SERVER, 0.0).address, SourceMode::Client)?;
                // A sample from before chronyd restarted, and now none.
                batch.source_sample(at(0), refclock, &sample(SERVER, 1e-6))?;
                let none = SourceData {
                    address: pps,
                    state: SourceState::Nonselectable,
                    mode: SourceMode::Refclock,
                    reachability: 0,
                    since_sample: None,
                    ..sample(SERVER, 0.0)
                };
                batch.source_report(at(64), refclock, &none)?;
                batch.source_report(at(64), server, &sample(SERVER, 2e-6))?;
                Ok((refclock, server, gone))
            })
            .expect("written");
        let sources = db.reader().sources().expect("sources");
        let order: Vec<(i64, bool)> = sources.iter().map(|s| (s.id, s.removed)).collect();
        assert_eq!(order, [(refclock, false), (server, false), (gone, true)]);
        let (state, values) = sources[0].report.clone().expect("a report");
        assert_eq!(state, "nonselectable");
        assert!(values.contains(&("reachability", 0.0)));
        assert!(
            !values.iter().any(|(c, _)| *c == "latest_measurement"),
            "{values:?}"
        );
        let (_, values) = sources[1].report.clone().expect("a report");
        assert!(values.contains(&("latest_measurement", 2e-6)));
        assert_eq!(sources[0].address, pps.to_string());
    }

    #[test]
    fn placeholders_an_older_daemon_recorded_are_left_out() {
        let mut db = Database::new("placeholders");
        let server = db
            .log
            .write(|batch| {
                // As the daemon once stored `IPADDR_ID` 1: eight hex
                // digits, an NTP source's mode.
                let placeholder = batch.source(
                    at(9),
                    Address::ReferenceId(1),
                    ReferenceId(0),
                    SourceMode::Client,
                    None,
                )?;
                let server = batch.source(
                    at(0),
                    sample(SERVER, 0.0).address,
                    ReferenceId(1),
                    SourceMode::Client,
                    None,
                )?;
                for (id, address) in [(placeholder, OTHER), (server, SERVER)] {
                    batch.source_sample(at(0), id, &sample(address, 1e-6))?;
                }
                batch.event(at(1), EventKind::SourceRemoved, Some(placeholder), None)?;
                batch.event(at(2), EventKind::Step, None, None)?;
                Ok(server)
            })
            .expect("written");
        let reader = db.reader();
        let sources = reader.sources().expect("sources");
        // The only one, and current, though the placeholder was seen later.
        assert_eq!(
            sources
                .iter()
                .map(|s| (s.id, s.removed))
                .collect::<Vec<_>>(),
            [(server, false)]
        );
        let overlay = reader
            .overlay(
                column(Table::SourceSample, "latest_measurement"),
                window(0, 10, 16),
            )
            .expect("an overlay");
        assert_eq!(
            overlay
                .lines
                .iter()
                .map(|l| l.source_id)
                .collect::<Vec<_>>(),
            [server]
        );
        let events = reader
            .events(START as f64, (START + 10) as f64, 10)
            .expect("events");
        assert_eq!(
            events.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            ["step"]
        );
        let (values, _) = reader
            .values(
                column(Table::SourceSample, "latest_measurement"),
                None,
                START as f64,
                (START + 10) as f64,
                10,
            )
            .expect("values");
        assert_eq!(values.len(), 1);
    }

    #[test]
    fn with_every_source_removed_none_is_current() {
        let mut db = Database::new("all-removed");
        db.log
            .write(|batch| {
                let id = batch.source(
                    at(0),
                    sample(SERVER, 0.0).address,
                    ReferenceId(1),
                    SourceMode::Client,
                    None,
                )?;
                batch.event(at(0), EventKind::SourceAdded, Some(id), None)?;
                batch.event(at(1), EventKind::SourceRemoved, Some(id), None)?;
                Ok(())
            })
            .expect("written");
        let sources = db.reader().sources().expect("sources");
        assert!(sources[0].removed);
    }

    /// chronyd's tracking: synchronized, its last update at second
    /// `reference`, or unsynchronized, with no reference time.
    fn reported(reference: Option<i64>) -> chronymon_control::report::Tracking {
        match reference {
            Some(second) => tracking(second, 1.0),
            None => chronymon_control::report::Tracking {
                reference_time: Timestamp::UNIX_EPOCH,
                leap: Leap::Unsynchronized,
                ..tracking(0, 1.0)
            },
        }
    }

    #[test]
    fn the_latest_tracking_is_chronyds_latest() {
        let mut db = Database::new("tracking-latest");
        let latest = |db: &Database| {
            db.reader()
                .latest_tracking()
                .expect("a read")
                .map(|t| (t.reference_time, t.leap))
        };
        // Synchronized, then not, then again, then not again, then
        // stepped back 50 s.
        let polls = [
            (0, Some(0)),
            (10, None),
            (20, Some(20)),
            (30, None),
            (40, Some(100)),
            (41, Some(50)),
        ];
        for (second, reference) in polls {
            let report = reported(reference);
            db.log
                .write(|batch| {
                    batch.tracking(at(second), &report)?;
                    batch.tracking_report(at(second), &report)
                })
                .expect("written");
            let expected = reference.map_or((0, "unsynchronized".to_owned()), |r| {
                ((START + r) * NS, "normal".to_owned())
            });
            assert_eq!(latest(&db), Some(expected), "at {second}");
        }
        // Every change kept, both times unsynchronized included, a
        // repeat of the last not.
        db.log
            .write(|batch| batch.tracking(at(42), &reported(Some(50))))
            .expect("written");
        let rows: i64 = db
            .log_connection()
            .query_row("SELECT COUNT(*) FROM tracking", [], |row| row.get(0))
            .expect("a count");
        assert_eq!(rows, i64::try_from(polls.len()).expect("a count"));
        // Unsynchronized is no time to chart.
        assert_eq!(
            db.reader().extent(Table::Tracking).expect("an extent"),
            Some((START as f64, (START + 100) as f64))
        );
        // Without a report, an older database's, the last row written.
        db.log_connection()
            .execute_batch("DROP TABLE tracking_report")
            .expect("dropped");
        assert_eq!(latest(&db), Some(((START + 50) * NS, "normal".to_owned())));
    }

    #[test]
    fn unsynchronized_is_a_span_and_a_break() {
        let mut db = Database::new("unsynchronized");
        db.log
            .write(|batch| {
                batch.event(at(0), EventKind::DaemonStart, None, None)?;
                // Updates, and between them: sync lost and regained, as
                // leap changes; lost, as an older daemon wrote it, a row at
                // reference time 0, until the update at 500 s; and lost at
                // 700 s until the daemon stopped.
                for second in (0..100).chain(200..390).chain(500..690).step_by(10) {
                    batch.tracking(at(second), &tracking(second, 1.0))?;
                }
                batch.leap_change(at(105), Leap::Normal, Leap::Unsynchronized)?;
                batch.leap_change(at(200), Leap::Unsynchronized, Leap::Normal)?;
                batch.tracking(at(400), &reported(None))?;
                batch.leap_change(at(700), Leap::Normal, Leap::Unsynchronized)?;
                // Regained with a leap second scheduled, then a change
                // between synchronized statuses, which is neither.
                batch.leap_change(at(750), Leap::Unsynchronized, Leap::Insert)?;
                batch.leap_change(at(760), Leap::Insert, Leap::Normal)?;
                batch.event(at(800), EventKind::DaemonStop, None, None)?;
                Ok(())
            })
            .expect("written");
        let reader = db.reader();
        let seconds = |spans: &[(i64, i64)]| -> Vec<(f64, f64)> {
            spans
                .iter()
                .map(|(a, b)| ((START + a) as f64, (START + b) as f64))
                .collect()
        };
        assert_eq!(
            reader
                .not_synchronized(window(0, 999, 100))
                .expect("spans")
                .unsynchronized,
            seconds(&[(105, 200), (400, 500), (700, 750)])
        );
        // Clipped to the window, and one that began before it found.
        assert_eq!(
            reader
                .not_synchronized(window(150, 450, 100))
                .expect("spans")
                .unsynchronized,
            seconds(&[(150, 200), (400, 450)])
        );
        assert_eq!(
            reader
                .not_synchronized(window(720, 999, 100))
                .expect("spans")
                .unsynchronized,
            seconds(&[(720, 750)])
        );
        // Each line breaks across the two between updates, though no
        // recording stopped there.
        let frequency = [column(Table::Tracking, "frequency")];
        let between = |series: &Series| -> Vec<f64> {
            series.plots[0]
                .gaps
                .iter()
                .map(|gap| series.at[*gap] - START as f64)
                .collect()
        };
        let series = reader
            .series(Table::Tracking, None, &frequency, window(0, 999, 1000))
            .expect("a series");
        let gaps = between(&series);
        assert_eq!(gaps.len(), 2, "{gaps:?}");
        assert!((90.0..200.0).contains(&gaps[0]), "{gaps:?}");
        assert!((380.0..500.0).contains(&gaps[1]), "{gaps:?}");
        let filled = reader
            .filled(
                Table::Tracking,
                &frequency,
                Table::LogTracking,
                &[column(Table::LogTracking, "frequency")],
                window(0, 999, 1000),
            )
            .expect("a series");
        assert_eq!(between(&filled), gaps);
    }

    #[test]
    fn the_local_reference_is_a_span_and_a_break() {
        let mut db = Database::new("local");
        // chronyd's tracking on its local reference
        // (`REF_GetReferenceParams`, chrony 4.8 `reference.c:1184`).
        let local = |second: i64| chronymon_control::report::Tracking {
            reference_id: ReferenceId::LOCAL,
            address: Address::Unspecified,
            stratum: 10,
            ..tracking(second - 1, 1.0)
        };
        let unsynchronized = reported(None);
        db.log
            .write(|batch| {
                batch.event(at(0), EventKind::DaemonStart, None, None)?;
                for second in (0..100).chain(300..400).chain(700..800).step_by(10) {
                    batch.tracking(at(second), &tracking(second, 1.0))?;
                }
                // Sources lost: unsynchronized, then the local reference,
                // until a source is selected again.
                let synchronized = tracking(90, 1.0);
                batch.leap_change(at(100), Leap::Normal, Leap::Unsynchronized)?;
                batch.reference_change(at(100), &synchronized, &unsynchronized)?;
                batch.leap_change(at(150), Leap::Unsynchronized, Leap::Normal)?;
                batch.reference_change(at(150), &unsynchronized, &local(150))?;
                batch.reference_change(at(300), &local(300), &synchronized)?;
                // Past its `distance`: on the local reference straight from
                // a source, until the daemon stopped.
                batch.reference_change(at(400), &synchronized, &local(400))?;
                batch.event(at(500), EventKind::DaemonStop, None, None)?;
                // Started again, its first read of the local reference.
                batch.event(at(600), EventKind::DaemonStart, None, None)?;
                batch.tracking(at(601), &local(601))?;
                batch.reference_change(at(700), &local(700), &synchronized)?;
                batch.event(at(900), EventKind::DaemonStop, None, None)?;
                Ok(())
            })
            .expect("written");
        let reader = db.reader();
        let seconds = |spans: &[(i64, i64)]| -> Vec<(f64, f64)> {
            spans
                .iter()
                .map(|(a, b)| ((START + a) as f64, (START + b) as f64))
                .collect()
        };
        assert_eq!(
            reader.not_synchronized(window(0, 999, 100)).expect("spans"),
            NotSynchronized {
                unsynchronized: seconds(&[(100, 150)]),
                local: seconds(&[(150, 300), (400, 500), (601, 700)]),
            }
        );
        // One that began before the window, found.
        assert_eq!(
            reader
                .not_synchronized(window(200, 250, 100))
                .expect("spans")
                .local,
            seconds(&[(200, 250)])
        );
        let series = reader
            .series(
                Table::Tracking,
                None,
                &[column(Table::Tracking, "frequency")],
                window(0, 999, 1000),
            )
            .expect("a series");
        let gaps: Vec<f64> = series.plots[0]
            .gaps
            .iter()
            .map(|gap| series.at[*gap] - START as f64)
            .collect();
        // Across each, though the daemon recorded throughout the first.
        assert_eq!(gaps.len(), 3, "{gaps:?}");
        assert!((90.0..300.0).contains(&gaps[0]), "{gaps:?}");
        assert!((390.0..600.0).contains(&gaps[1]), "{gaps:?}");
        assert!((600.0..700.0).contains(&gaps[2]), "{gaps:?}");
    }

    #[test]
    fn a_leap_second_is_not_unsynchronized() {
        let mut db = Database::new("leap-second");
        db.log
            .write(|batch| {
                batch.event(at(0), EventKind::DaemonStart, None, None)?;
                for second in (0..200).step_by(10) {
                    batch.tracking(at(second), &tracking(second, 1.0))?;
                }
                // The inserted second, as chronyd reports it
                // (`REF_GetReferenceParams`, chrony 4.8 `reference.c:1178`).
                batch.leap_change(at(100), Leap::Insert, Leap::Unsynchronized)?;
                batch.leap_change(at(101), Leap::Unsynchronized, Leap::Normal)?;
                Ok(())
            })
            .expect("written");
        let reader = db.reader();
        assert!(
            reader
                .not_synchronized(window(0, 199, 100))
                .expect("spans")
                .unsynchronized
                .is_empty()
        );
        let series = reader
            .series(
                Table::Tracking,
                None,
                &[column(Table::Tracking, "frequency")],
                window(0, 199, 1000),
            )
            .expect("a series");
        assert!(
            series.plots[0].gaps.is_empty(),
            "{:?}",
            series.plots[0].gaps
        );
    }

    /// The plan of `sql`, one line per step.
    fn plan(reader: &Reader, sql: &str) -> Vec<String> {
        let mut statement = reader
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .expect("a plan");
        let nulls = vec![Value::Null; statement.parameter_count()];
        statement
            .query_map(rusqlite::params_from_iter(nulls), |row| {
                row.get::<_, String>(3)
            })
            .expect("a plan")
            .collect::<rusqlite::Result<_>>()
            .expect("a plan")
    }

    /// Whether `plan` reads every row of `table`.
    fn scans(plan: &[String], table: &str) -> bool {
        plan.iter().any(|step| {
            *step == format!("SCAN {table}") || step.starts_with(&format!("SCAN {table} "))
        })
    }

    #[test]
    fn reads_by_index() {
        let db = Database::new("plans");
        let reader = db.reader();
        let some = Key::Id(1);
        for table in Table::ALL {
            let name = table.name();
            let columns: Vec<Column> = table
                .columns()
                .iter()
                .filter_map(|c| table.column(c))
                .collect();
            let mut queries = vec![
                extent_sql(table, Order::First),
                extent_sql(table, Order::Last),
                buckets_sql(table, None, &columns),
                values_sql(columns[0], None),
            ];
            if table.per_source() {
                queries.push(buckets_sql(table, Some(&some), &columns));
                queries.push(values_sql(columns[0], Some(&some)));
            }
            if table.by_id() {
                queries.push(latest_sql(table, "''"));
                queries.push(overlay_sql(table, columns[0].name));
            }
            for sql in queries {
                let plan = plan(&reader, &sql);
                assert!(!scans(&plan, name), "{sql}: {plan:?}");
                assert!(
                    !plan
                        .iter()
                        .any(|step| step.contains("TEMP B-TREE FOR ORDER BY")),
                    "{sql}: {plan:?}"
                );
            }
        }
        let sources = plan(&reader, &sources_sql());
        assert!(!scans(&sources, "event"), "{sources:?}");
        let written = plan(&reader, &last_written_sql());
        for table in WRITTEN {
            assert!(!scans(&written, table), "{written:?}");
        }
        for (sql, table) in [
            (UNSYNCHRONIZED_ROWS, "tracking"),
            (SYNCHRONIZED_AFTER, "tracking"),
            (FIRST_TRACKING_FROM, "tracking"),
            (EVENTS_OF_KIND, "event"),
            (EVENT_OF_KIND_BEFORE, "event"),
        ] {
            let plan = plan(&reader, sql);
            assert!(!scans(&plan, table), "{sql}: {plan:?}");
            assert!(
                !plan
                    .iter()
                    .any(|step| step.contains("TEMP B-TREE FOR ORDER BY")),
                "{sql}: {plan:?}"
            );
        }
    }

    #[test]
    fn the_sky_mask_averages_signal_by_cell() {
        use crate::writer::GnssSatellite;
        let mut database = Database::new("sky-mask");
        let satellite = |azimuth: f64, elevation: f64, snr: Option<f64>| GnssSatellite {
            constellation: "GPS".to_owned(),
            svid: 1,
            azimuth: Some(azimuth),
            elevation: Some(elevation),
            snr,
            used: snr.is_some(),
        };
        database
            .log
            .write(|batch| {
                let at = |n: i64| Timestamp::from_second(START + n * 60).expect("a time");
                batch.gnss_satellites(
                    at(0),
                    "gps0",
                    &[
                        satellite(12.0, 34.0, Some(40.0)),
                        satellite(18.0, 38.0, Some(30.0)),
                    ],
                )?;
                batch.gnss_satellites(
                    at(1),
                    "gps0",
                    &[satellite(45.0, 5.0, None), satellite(46.0, 6.0, Some(20.0))],
                )?;
                // Overhead counts in the top cell.
                batch.gnss_satellites(at(2), "gps0", &[satellite(0.0, 90.0, Some(45.0))])
            })
            .expect("written");
        #[expect(clippy::cast_precision_loss, reason = "test times")]
        let cells = database
            .reader()
            .sky_mask(START as f64, (START + 600) as f64, 10.0)
            .expect("read");
        let flat: Vec<(f64, f64, Option<f64>, i64, i64)> = cells
            .iter()
            .map(|c| (c.azimuth, c.elevation, c.snr_mean, c.readings, c.unheard))
            .collect();
        assert_eq!(
            flat,
            [
                (0.0, 80.0, Some(45.0), 1, 0),
                (10.0, 30.0, Some(35.0), 2, 0),
                (40.0, 0.0, Some(20.0), 2, 1)
            ]
        );
    }
}
