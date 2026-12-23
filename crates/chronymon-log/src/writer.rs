//! Opening the database to write it, migrating it, and the rows the
//! daemon writes.

use std::cell::Cell;
use std::fmt::Display;
use std::path::Path;
use std::time::Duration;

use chronymon::event::EventKind;
use chronymon_control::report::Address;
use chronymon_control::report::Leap;
use chronymon_control::report::NtpData;
use chronymon_control::report::ReferenceId;
use chronymon_control::report::SelectData;
use chronymon_control::report::ServerStats;
use chronymon_control::report::SourceData;
use chronymon_control::report::SourceMode;
use chronymon_control::report::SourceStats;
use chronymon_control::report::Tracking;
use jiff::Timestamp;
use rusqlite::Connection;
use rusqlite::OptionalExtension as _;
use rusqlite::params;
use rusqlite::params_from_iter;
use rusqlite::types::Value;

use crate::chrony_log::Line;
use crate::error::Error;
use crate::error::Result;
use crate::schema::APPLIANCE_TIMING_COLUMNS;
use crate::schema::APPLIANCES;
use crate::schema::CHRONY_CONFIG_ERROR;
use crate::schema::CLIENTS_LOCAL;
use crate::schema::COMMIT_INTERVAL;
use crate::schema::GEOIP_DATABASE;
use crate::schema::HEALTH;
use crate::schema::INODE_KEY;
use crate::schema::LOG_FILE_ASIDE;
use crate::schema::LOG_FILE_BACK;
use crate::schema::LOG_TABLES;
use crate::schema::LOG_TABLES_ASIDE;
use crate::schema::LOG_TABLES_BACK;
use crate::schema::META;
use crate::schema::POOL_ADDRESSES;
use crate::schema::PRUNED;
use crate::schema::RECEIVER_PLACE;
use crate::schema::REFCLOCK_LOCKS;
use crate::schema::RETENTION_DAYS;
use crate::schema::RefclockLock;
use crate::schema::SOURCE_NAMES;
use crate::schema::TABLES;
use crate::schema::TEMPCOMP;
use crate::schema::TEMPCOMP_FROM_FIRST;
use crate::schema::TEMPCOMP_SINCE;
use crate::schema::TRACKING_ASIDE;
use crate::schema::TRACKING_BACK;
use crate::schema::TRACKING_REPORT;
use crate::schema::TROUBLES;
use crate::schema::Tempcomp;
use crate::schema::Trouble;
use crate::schema::VERSION;
use crate::schema::WATCHED_APPLIANCE;
use crate::schema::WHOLE_LINES;
use crate::schema::pool_aside;
use crate::schema::pool_back;
use crate::schema::pool_carried;
use crate::schema::tempcomp_since_first;
use crate::text;
use crate::timestamp::to_stored;

/// How long a statement waits for another writer -- an operator's
/// `sqlite3`, say -- before failing.  WAL readers never block it.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The savepoint a write is.
const SAVEPOINT: &str = "write";

/// Why a batch SQLite ended itself is lost: the error that ended it was
/// returned before.
const ENDED_EARLIER: &str = "ended by an earlier error";

/// `tracking`'s columns, as `tracking` and `tracking_report` both have
/// them, in [`tracking_values`]' order.
const TRACKING_COLUMNS: &str = "at, reference_time, reference_id, reference_address, stratum,
    leap, current_correction, last_offset, rms_offset, frequency, residual_frequency, skew,
    root_delay, root_dispersion, last_update_interval";

/// The parameters `?1` to `?15` of [`TRACKING_COLUMNS`].
const TRACKING_PARAMETERS: &str =
    "?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15";

/// The last `tracking` row written.
const LAST_TRACKING: &str = "SELECT reference_time, reference_id, last_offset, rms_offset
    FROM tracking ORDER BY rowid DESC LIMIT 1";

/// A `tracking` report read at `at`, as [`TRACKING_COLUMNS`].
fn tracking_values(at: Timestamp, t: &Tracking) -> Result<[Value; 15]> {
    Ok([
        Value::Integer(to_stored(at)?),
        Value::Integer(to_stored(t.reference_time)?),
        Value::Integer(i64::from(t.reference_id.0)),
        Value::Text(address(t.address)),
        Value::Integer(i64::from(t.stratum)),
        Value::Text(text::leap(t.leap).to_owned()),
        Value::Real(t.current_correction.get()),
        Value::Real(t.last_offset.get()),
        Value::Real(t.rms_offset.get()),
        Value::Real(t.frequency.get()),
        Value::Real(t.residual_frequency.get()),
        Value::Real(t.skew.get()),
        Value::Real(t.root_delay.get()),
        Value::Real(t.root_dispersion.get()),
        Value::Real(t.last_update_interval.get()),
    ])
}

/// What the daemon last saw of chronyd, for the `status` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChronydState {
    /// Answering.
    Up,
    /// Not answering.
    Down,
    /// Answering with replies this version cannot decode.
    Unsupported,
}

impl ChronydState {
    /// The name stored in the status row and shown.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Down => "down",
            Self::Unsupported => "unsupported",
        }
    }
}

/// What gpsd says of one receiver, as `gnss` holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Gnss {
    /// TPV's fix mode: 0 unknown, 1 no fix, 2 2D, 3 3D.
    pub mode: i64,
    /// TPV's status, if given: 7 a surveyed-in position.
    pub status: Option<i64>,
    /// SKY's satellites used and seen.
    pub satellites_used: Option<i64>,
    pub satellites_seen: Option<i64>,
    /// SKY's dilutions of precision: geometric, position, horizontal,
    /// vertical, time.
    pub gdop: Option<f64>,
    pub pdop: Option<f64>,
    pub hdop: Option<f64>,
    pub vdop: Option<f64>,
    pub tdop: Option<f64>,
}

/// The host's health as one read found it, as `host_health` holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct HostHealth {
    /// Degrees Celsius; `None` without a thermal zone.
    pub cpu_temperature: Option<f64>,
    /// Load averages over 1, 5 and 15 minutes.
    pub load: [f64; 3],
    /// Bytes; `None` when not read.
    pub memory_total: Option<u64>,
    pub memory_available: Option<u64>,
    /// Bytes received and sent on every interface but loopback since
    /// boot.
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

/// One read of an appliance's status, as `appliance` holds it: what it
/// said, or why it could not be read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ApplianceStatus {
    pub name: String,
    pub error: Option<String>,
    pub model: Option<String>,
    pub version: Option<String>,
    /// Seconds.
    pub uptime: Option<i64>,
    pub status: Option<String>,
    pub stratum: Option<i64>,
    pub leap: Option<String>,
    /// Seconds.
    pub clock_jitter: Option<f64>,
    pub system_jitter: Option<f64>,
    /// ppm.
    pub pll_frequency: Option<f64>,
    /// Packets a second.
    pub rx_rate: Option<f64>,
    pub tx_rate: Option<f64>,
    pub clients: Option<i64>,
    pub gnss_mode: Option<String>,
    pub sats_seen: Option<i64>,
    pub sats_used: Option<i64>,
    /// dB-Hz.
    pub snr_mean: Option<f64>,
    /// Degrees Celsius.
    pub temperature: Option<f64>,
    /// Volts.
    pub power: Option<f64>,
    /// A share, 0 to 1.
    pub cpu: Option<f64>,
    /// MiB.
    pub memory_used: Option<f64>,
    pub memory_total: Option<f64>,
    /// Degrees Celsius.
    pub board_temperature: Option<f64>,
    pub oscillator_temperature: Option<f64>,
    /// Percent of the oscillator's control range.
    pub discipline: Option<f64>,
    /// Seconds: the GNSS PPS's standard deviation, and the offsets of
    /// the PPS input, output and holdover from it.
    pub pps_gps_stddev: Option<f64>,
    pub pps_in_offset: Option<f64>,
    pub pps_out_offset: Option<f64>,
    pub pps_hold_offset: Option<f64>,
    /// Parts per billion.
    pub pps_gps_frequency: Option<f64>,
    pub pps_out_frequency: Option<f64>,
    pub ptp_state: Option<String>,
    pub power_status: Option<String>,
    pub clients_v4: Option<i64>,
    pub clients_v6: Option<i64>,
}

/// One of a watched appliance's NTP sources, as its ntpd's peer table
/// shows it, as `appliance_source` holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct ApplianceSource {
    /// Its mark: `*`, `o`, `+`, `-`, `x`, `#` or a space.
    pub tally: String,
    pub remote: String,
    pub refid: String,
    pub stratum: Option<i64>,
    /// `l`, `u`, `p`, `b`, `m` or `s`.
    pub kind: Option<String>,
    /// Seconds since its last packet.
    pub since: Option<i64>,
    /// Seconds.
    pub poll: Option<i64>,
    pub reach: Option<i64>,
    /// Seconds.
    pub delay: Option<f64>,
    pub offset: Option<f64>,
    pub jitter: Option<f64>,
}

/// chronyd's clients from one country, as `client_country` holds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientCountry {
    /// ISO 3166-1 alpha-2.
    pub country: String,
    pub clients: u64,
    pub active: u64,
}

/// chronyd's client log, counted, as `client_counts` holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientCounts {
    pub clients: u64,
    pub ipv4: u64,
    pub ipv6: u64,
    /// Clients whose last request was within `window` seconds.
    pub active: u64,
    pub window: u64,
    /// Of `clients` and of `active`, those on the LAN.
    pub local: u64,
    pub local_active: u64,
}

/// One of the busiest clients, as `client_top` holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopClient {
    pub address: String,
    pub ntp_hits: u64,
    pub ntp_drops: u64,
    /// Log2 seconds between requests.
    pub interval: Option<i64>,
    /// Seconds since its last request.
    pub last_ago: Option<u64>,
    /// Whether it is on the LAN.
    pub local: bool,
}

/// One satellite of a receiver's, as `gnss_satellite` holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct GnssSatellite {
    pub constellation: String,
    pub svid: i64,
    /// Degrees.
    pub azimuth: Option<f64>,
    pub elevation: Option<f64>,
    /// dB-Hz.
    pub snr: Option<f64>,
    pub used: bool,
}

/// One of the NTP Pool's monitors of this server, as `pool_monitor`
/// holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct PoolMonitor {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub status: String,
    pub score: Option<f64>,
    /// Mean round trip, ms.
    pub avg_rtt: Option<f64>,
    /// When it last scored.
    pub at: Option<Timestamp>,
    /// The offset it last measured, seconds, and its round trip, ms.
    pub offset: Option<f64>,
    pub rtt: Option<f64>,
}

/// One constellation of a receiver's satellites, as
/// `gnss_constellation` holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct GnssConstellation {
    /// `GPS`, `Galileo`, ...
    pub name: String,
    pub seen: u64,
    pub used: u64,
    /// Mean signal-to-noise ratios, dB-Hz, of those seen and of those
    /// used that have one.
    pub snr_mean: Option<f64>,
    pub snr_used_mean: Option<f64>,
}

/// One NTP Pool score, as `pool_score` holds it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PoolScore {
    /// When the pool scored it.
    pub at: Timestamp,
    pub score: f64,
    pub step: f64,
    /// The offset the pool's monitor measured, seconds, if given.
    pub offset: Option<f64>,
}

/// An unsigned count as SQLite's signed integer, saturating.
fn stored_count(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// A file as its file system knows it, the same across renames: its
/// inode.  Not its device, whose number can change across boots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    /// Its inode.
    pub inode: u64,
}

/// How far a log file was read, and how to tell it is still the file
/// read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogFile {
    /// Its length then.
    pub length: u64,
    /// The bytes read, up to the last whole line.
    pub read: u64,
    /// The bytes just before `read`: gone or changed, the file is
    /// another.
    pub fingerprint: Vec<u8>,
    /// Whether its header was refused, so none of it is read.
    pub rejected: bool,
}

/// The database, open for writing.
#[derive(Debug)]
pub struct Log {
    connection: Connection,
    /// Whether a batch, one transaction across writes, is open.
    batch: bool,
    /// Whether an event was written since [`Log::take_event`] last asked.
    event: Cell<bool>,
}

impl Log {
    /// Open or create the database at `path`, migrating it to
    /// [`VERSION`].
    pub fn open(path: &Path) -> Result<Self> {
        let connection = Connection::open(path).map_err(|source| Error::Open {
            path: path.to_owned(),
            source,
        })?;
        Self::configure(connection)
    }

    /// An in-memory database, for tests.
    pub fn in_memory() -> Result<Self> {
        Self::configure(Connection::open_in_memory()?)
    }

    fn configure(connection: Connection) -> Result<Self> {
        // WAL lets readers read while the daemon writes; NORMAL rather
        // than FULL: a power cut may lose the last commits, those the
        // kernel had not yet written out, seconds of them, but leaves
        // the database sound.
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        let mut log = Self {
            connection,
            batch: false,
            event: Cell::new(false),
        };
        log.migrate()?;
        // A write's savepoint inside a batch keeps a journal of what it
        // changes, a file past a few pages but for this: on a Raspberry
        // Pi, the SD card the batch spares.  After `migrate`, whose
        // rebuilds would sort in memory.
        log.connection.pragma_update(None, "temp_store", "MEMORY")?;
        Ok(log)
    }

    /// Bring the database to [`VERSION`]: refuse a newer one, create
    /// what an older or empty one lacks.
    fn migrate(&mut self) -> Result<()> {
        let transaction = self.connection.transaction()?;
        transaction.execute_batch(META)?;
        let found: Option<i64> = transaction
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(found) = found
            && found > VERSION
        {
            return Err(Error::NewerSchema {
                found,
                supported: VERSION,
            });
        }
        // Schema 2 and 3's log tables, keyed by part of a line, set aside
        // for [`TABLES`] to make them anew, then copied in.
        let rekey = found.is_some_and(|found| (LOG_TABLES..WHOLE_LINES).contains(&found));
        if rekey {
            transaction.execute_batch(LOG_TABLES_ASIDE)?;
        }
        // An older `tracking`, unique by reference time, likewise.
        let rebuild = found.is_some_and(|found| found < TRACKING_REPORT);
        if rebuild {
            transaction.execute_batch(TRACKING_ASIDE)?;
        }
        // Schema 4 and 5's `log_file`, by device and inode, likewise.
        // Older ones' are dropped by `rekey`, or not there.
        let inodes = found.is_some_and(|found| (WHOLE_LINES..INODE_KEY).contains(&found));
        if inodes {
            transaction.execute_batch(LOG_FILE_ASIDE)?;
        }
        if let Some(found) = found.filter(|found| pool_carried(*found)) {
            transaction.execute_batch(&pool_aside(found))?;
        }
        transaction.execute_batch(TABLES)?;
        if inodes {
            transaction.execute_batch(LOG_FILE_BACK)?;
        }
        if rekey {
            transaction.execute_batch(LOG_TABLES_BACK)?;
        }
        if rebuild {
            transaction.execute_batch(TRACKING_BACK)?;
        }
        if found.is_some_and(|found| found < TEMPCOMP_FROM_FIRST) {
            transaction.execute_batch(&tempcomp_since_first())?;
        }
        // Schema 12's client tables, made without `local`.
        if found == Some(HEALTH) {
            transaction.execute_batch(CLIENTS_LOCAL)?;
        }
        // The pool tables, by address from schema 18: set aside before
        // `TABLES` makes them anew, then copied in.
        if let Some(found) = found.filter(|found| pool_carried(*found)) {
            transaction.execute_batch(&pool_back(found))?;
        }
        // Schema 15's `appliance`, made without its timing columns.
        if found == Some(APPLIANCES) {
            transaction.execute_batch(APPLIANCE_TIMING_COLUMNS)?;
        }
        transaction.execute(
            "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![VERSION.to_string()],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// [`Log::write_with`], with this crate's errors.
    pub fn write<T>(&mut self, f: impl FnOnce(&Batch<'_>) -> Result<T>) -> Result<T> {
        self.write_with(f)
    }

    /// Write one poll's rows together, so a reader never sees half a
    /// poll: any error, `f`'s or the commit's, rolls them all back.
    ///
    /// A savepoint: outside a batch it begins and commits a transaction
    /// as `BEGIN` and `COMMIT` would; inside one it is committed with
    /// the batch, and an error undoes this write alone.  An error that
    /// lost the batch, though, all of it, is returned as
    /// [`Error::BatchLost`].
    pub fn write_with<T, E: From<Error> + Display>(
        &mut self,
        f: impl FnOnce(&Batch<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        if self.batch {
            // SQLite ends a transaction itself on some errors, a full disk
            // or an I/O error: a write now would commit on its own.
            if self.connection.is_autocommit() {
                self.batch = false;
                return Err(Error::BatchLost(ENDED_EARLIER.to_owned()).into());
            }
        } else if !self.connection.is_autocommit() {
            // What `BEGIN` refuses, and a savepoint would nest inside: a
            // transaction that even `end_failed` could not end.
            return Err(Error::Unfinished.into());
        }
        self.connection
            .execute_batch(&format!("SAVEPOINT {SAVEPOINT}"))
            .map_err(Error::from)?;
        let outcome = f(&Batch {
            connection: &self.connection,
            event: &self.event,
        });
        let written = outcome.and_then(|result| {
            self.connection
                .execute_batch(&format!("RELEASE {SAVEPOINT}"))
                .map(|()| result)
                .map_err(|e| Error::from(e).into())
        });
        written.map_err(|e| self.undo(e))
    }

    /// Undo a failed write, and say why it failed: `error`, or that the
    /// batch it was in is lost.
    fn undo<E: From<Error> + Display>(&mut self, error: E) -> E {
        let undone = self
            .connection
            .execute_batch(&format!("ROLLBACK TO {SAVEPOINT}; RELEASE {SAVEPOINT}"));
        if !self.batch {
            self.end_failed();
            return error;
        }
        if undone.is_ok() && !self.connection.is_autocommit() {
            return error;
        }
        self.batch = false;
        self.end_failed();
        Error::BatchLost(error.to_string()).into()
    }

    /// End a transaction that a failed write or commit left open: a
    /// write's `ROLLBACK TO` and `RELEASE` can fail where a plain
    /// `ROLLBACK` still works.
    fn end_failed(&self) {
        if !self.connection.is_autocommit() {
            // A failure leaves it to the next write to refuse.
            let _ignored = self.connection.execute_batch("ROLLBACK");
        }
    }

    /// Open a batch: one transaction around the writes that follow, so
    /// that the disk sees them in one commit, [`Log::commit`]'s.
    /// Immediate, so that another writer's lock fails it here, not in a
    /// write.
    pub fn begin(&mut self) -> Result<()> {
        if self.batch || !self.connection.is_autocommit() {
            return Err(Error::Unfinished);
        }
        self.connection.execute_batch("BEGIN IMMEDIATE")?;
        self.batch = true;
        Ok(())
    }

    /// Commit the open batch, if one is.  A batch that cannot be
    /// committed is rolled back and lost, not tried again.
    pub fn commit(&mut self) -> Result<()> {
        if !std::mem::take(&mut self.batch) {
            return Ok(());
        }
        if self.connection.is_autocommit() {
            return Err(Error::BatchLost(ENDED_EARLIER.to_owned()));
        }
        self.connection.execute_batch("COMMIT").map_err(|e| {
            self.end_failed();
            Error::BatchLost(e.to_string())
        })
    }

    /// Whether an event was written since this last asked: a batch with
    /// one is worth committing soon, for the pages to see it.
    pub fn take_event(&self) -> bool {
        self.event.take()
    }
}

/// The rows of one poll, written in one transaction.
#[derive(Debug)]
pub struct Batch<'a> {
    connection: &'a Connection,
    /// Set when an event is written.
    event: &'a Cell<bool>,
}

/// An inode or a file length, as SQLite's signed integers hold them.
fn stored_u64(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| Error::Range(value))
}

fn loaded_u64(value: i64) -> Result<u64> {
    u64::try_from(value).map_err(|_| Error::Negative(value))
}

/// When a source's last sample arrived, as of `at`; `None` before its
/// first.
fn sample_time(at: Timestamp, s: &SourceData) -> Result<Option<Timestamp>> {
    s.since_sample
        .map(|age| at.checked_sub(age).map_err(|_| Error::Timestamp))
        .transpose()
}

/// How a source's address is stored: the IP address, or a refclock's
/// reference ID in hex.
fn address(address: Address) -> String {
    address.to_string()
}

impl Batch<'_> {
    /// A fact about the database or the daemon's last run, by key.
    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .connection
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Record a fact under `key`.
    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.connection.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Record chronyd's refclocks locked to others, as its configuration
    /// now says, in place of those recorded before.
    pub fn refclock_locks(&self, locks: &[RefclockLock]) -> Result<()> {
        let stored: Vec<String> = locks.iter().map(|lock| lock.stored()).collect();
        self.set_meta(REFCLOCK_LOCKS, &stored.join("\n"))
    }

    /// Whether the daemon's last read of chronyd's configuration, by
    /// this run or an earlier one, failed.
    pub fn chrony_config_failed(&self) -> Result<bool> {
        Ok(self
            .meta(CHRONY_CONFIG_ERROR)?
            .is_some_and(|error| !error.is_empty()))
    }

    /// Record why the daemon's last read of chronyd's configuration
    /// failed, or, `None`, that it did not.
    pub fn chrony_config_error(&self, error: Option<&str>) -> Result<()> {
        self.set_meta(CHRONY_CONFIG_ERROR, error.unwrap_or_default())
    }

    /// Record chronyd's `tempcomp` line, or that it has none, as its
    /// configuration says at `at`: a change from the one recorded
    /// before journaled, and a change of sensor recorded as when the
    /// readings start being this one's.  The first one recorded is no
    /// change, but the readings start then too: those before, read from
    /// tempcomp.log, may be another sensor's.
    pub fn tempcomp(&self, at: Timestamp, tempcomp: Option<&Tempcomp>) -> Result<()> {
        let recorded = self.meta(TEMPCOMP)?;
        if recorded.is_none() && tempcomp.is_some() {
            self.set_meta(TEMPCOMP_SINCE, &to_stored(at)?.to_string())?;
        }
        let before = recorded.as_deref().and_then(Tempcomp::parse);
        if recorded.is_some() && before.as_ref() != tempcomp {
            let line =
                |t: Option<&Tempcomp>| t.map_or_else(|| "none".to_owned(), ToString::to_string);
            let detail = format!("{} to {}", line(before.as_ref()), line(tempcomp));
            self.event(at, EventKind::TempcompChanged, None, Some(&detail))?;
            if before.as_ref().map(|t| &t.sensor) != tempcomp.map(|t| &t.sensor) {
                self.set_meta(TEMPCOMP_SINCE, &to_stored(at)?.to_string())?;
            }
        }
        self.set_meta(
            TEMPCOMP,
            &tempcomp.map(Tempcomp::stored).unwrap_or_default(),
        )
    }

    /// Record that the daemon, started at `at`, polls every `seconds`.
    pub fn poll_interval(&self, at: Timestamp, seconds: f64) -> Result<()> {
        self.connection.execute(
            "INSERT INTO poll_interval (at, seconds) VALUES (?1, ?2)",
            params![to_stored(at)?, seconds],
        )?;
        Ok(())
    }

    /// Record that the daemon's run commits what it polls every
    /// `seconds`.
    pub fn commit_interval(&self, seconds: f64) -> Result<()> {
        self.set_meta(COMMIT_INTERVAL, &seconds.to_string())
    }

    /// Forget chronyd's `tempcomp` line, its configuration not read: not
    /// that it has none, which would journal a change, but not known.
    /// The next one recorded is the first.
    pub fn forget_tempcomp(&self) -> Result<()> {
        self.connection
            .execute("DELETE FROM meta WHERE key = ?1", params![TEMPCOMP])?;
        Ok(())
    }

    /// Record what the daemon's watchers find wrong now, in place of
    /// what was recorded before.
    pub fn troubles(&self, troubles: &[Trouble]) -> Result<()> {
        let stored: Vec<String> = troubles.iter().map(Trouble::stored).collect();
        self.set_meta(TROUBLES, &stored.join("\n"))
    }

    /// Record the host's health as of `at`.
    pub fn host_health(&self, at: Timestamp, health: &HostHealth) -> Result<()> {
        self.connection.execute(
            "INSERT INTO host_health (at, cpu_temperature, load1, load5, load15,
                 memory_total, memory_available, rx_bytes, tx_bytes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                to_stored(at)?,
                health.cpu_temperature,
                health.load[0],
                health.load[1],
                health.load[2],
                health.memory_total.map(stored_count),
                health.memory_available.map(stored_count),
                stored_count(health.rx_bytes),
                stored_count(health.tx_bytes)
            ],
        )?;
        Ok(())
    }

    /// Record chronyd's client log as counted at `at`, and its busiest
    /// clients in place of those recorded before.
    /// Record a read of an appliance's status at `at`.
    /// Record that this database watches the appliance `name` alone, in
    /// place of chronyd.
    pub fn watched_appliance(&self, name: &str) -> Result<()> {
        self.set_meta(WATCHED_APPLIANCE, name)
    }

    /// The watched appliance `name`'s NTP sources, as read at `at`.
    pub fn appliance_sources(
        &self,
        at: Timestamp,
        name: &str,
        sources: &[ApplianceSource],
    ) -> Result<()> {
        let at = to_stored(at)?;
        let mut insert = self.connection.prepare(
            "INSERT INTO appliance_source (at, name, tally, remote, refid, stratum, type, since,
                 poll, reach, delay, offset, jitter)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )?;
        for s in sources {
            insert.execute(params![
                at, name, s.tally, s.remote, s.refid, s.stratum, s.kind, s.since, s.poll, s.reach,
                s.delay, s.offset, s.jitter
            ])?;
        }
        Ok(())
    }

    /// Record the names a watched appliance's sources are shown by,
    /// each `(address, name)`.
    pub fn source_names(&self, names: &[(String, String)]) -> Result<()> {
        let joined: Vec<String> = names.iter().map(|(a, n)| format!("{a}={n}")).collect();
        self.set_meta(SOURCE_NAMES, &joined.join(","))
    }

    pub fn appliance(&self, at: Timestamp, a: &ApplianceStatus) -> Result<()> {
        self.connection.execute(
            "INSERT INTO appliance (at, name, error, model, version, uptime, status, stratum, leap,
                 clock_jitter, system_jitter, pll_frequency, rx_rate, tx_rate, clients, gnss_mode,
                 sats_seen, sats_used, snr_mean, temperature, power, cpu, memory_used, memory_total,
                 board_temperature, oscillator_temperature, discipline, pps_gps_stddev,
                 pps_in_offset, pps_out_offset, pps_hold_offset, pps_gps_frequency,
                 pps_out_frequency, ptp_state, power_status, clients_v4, clients_v6)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                 ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33,
                 ?34, ?35, ?36, ?37)",
            params![
                to_stored(at)?,
                a.name,
                a.error,
                a.model,
                a.version,
                a.uptime,
                a.status,
                a.stratum,
                a.leap,
                a.clock_jitter,
                a.system_jitter,
                a.pll_frequency,
                a.rx_rate,
                a.tx_rate,
                a.clients,
                a.gnss_mode,
                a.sats_seen,
                a.sats_used,
                a.snr_mean,
                a.temperature,
                a.power,
                a.cpu,
                a.memory_used,
                a.memory_total,
                a.board_temperature,
                a.oscillator_temperature,
                a.discipline,
                a.pps_gps_stddev,
                a.pps_in_offset,
                a.pps_out_offset,
                a.pps_hold_offset,
                a.pps_gps_frequency,
                a.pps_out_frequency,
                a.ptp_state,
                a.power_status,
                a.clients_v4,
                a.clients_v6
            ],
        )?;
        Ok(())
    }

    /// Replace the clients by country with `countries`, counted at `at`
    /// by the database `source` describes.
    pub fn client_countries(
        &self,
        at: Timestamp,
        countries: &[ClientCountry],
        source: &str,
    ) -> Result<()> {
        self.set_meta(GEOIP_DATABASE, source)?;
        let at = to_stored(at)?;
        self.connection.execute("DELETE FROM client_country", [])?;
        let mut insert = self.connection.prepare(
            "INSERT INTO client_country (country, at, clients, active) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for country in countries {
            insert.execute(params![
                country.country,
                at,
                stored_count(country.clients),
                stored_count(country.active)
            ])?;
        }
        Ok(())
    }

    pub fn clients(&self, at: Timestamp, counts: &ClientCounts, top: &[TopClient]) -> Result<()> {
        let at = to_stored(at)?;
        self.connection.execute(
            "INSERT INTO client_counts (at, clients, ipv4, ipv6, active, window, local,
                 local_active)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                at,
                stored_count(counts.clients),
                stored_count(counts.ipv4),
                stored_count(counts.ipv6),
                stored_count(counts.active),
                stored_count(counts.window),
                stored_count(counts.local),
                stored_count(counts.local_active)
            ],
        )?;
        self.connection.execute("DELETE FROM client_top", [])?;
        let mut insert = self.connection.prepare(
            "INSERT INTO client_top (rank, at, address, ntp_hits, ntp_drops, interval, last_ago,
                 local)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for (rank, client) in top.iter().enumerate() {
            insert.execute(params![
                i64::try_from(rank).unwrap_or(i64::MAX),
                at,
                client.address,
                stored_count(client.ntp_hits),
                stored_count(client.ntp_drops),
                client.interval,
                client.last_ago.map(stored_count),
                client.local
            ])?;
        }
        Ok(())
    }

    /// Record `device`'s satellites as of `at`.
    pub fn gnss_satellites(
        &self,
        at: Timestamp,
        device: &str,
        satellites: &[GnssSatellite],
    ) -> Result<()> {
        let at = to_stored(at)?;
        let mut insert = self.connection.prepare(
            "INSERT INTO gnss_satellite (at, device, constellation, svid, azimuth, elevation,
                 snr, used)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for s in satellites {
            insert.execute(params![
                at,
                device,
                s.constellation,
                s.svid,
                s.azimuth,
                s.elevation,
                s.snr,
                s.used
            ])?;
        }
        Ok(())
    }

    /// Record the NTP Pool's monitors in place of those recorded before.
    pub fn pool_monitors(&self, address: &str, monitors: &[PoolMonitor]) -> Result<()> {
        self.connection
            .execute("DELETE FROM pool_monitor WHERE address = ?1", [address])?;
        let mut insert = self.connection.prepare(
            "INSERT OR REPLACE INTO pool_monitor (address, id, name, type, status, score, avg_rtt,
                 at, offset, rtt)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        for m in monitors {
            insert.execute(params![
                address,
                m.id,
                m.name,
                m.kind,
                m.status,
                m.score,
                m.avg_rtt,
                m.at.map(to_stored).transpose()?,
                m.offset,
                m.rtt
            ])?;
        }
        Ok(())
    }

    /// Delete rows from before `before` from the measurement tables
    /// ([`PRUNED`]), at most `most` from each: a little at a time, so a
    /// first prune of a large database never holds the writer long.
    /// Returns how many were deleted.
    pub fn prune(&self, before: Timestamp, most: usize) -> Result<usize> {
        let before = to_stored(before)?;
        let most = i64::try_from(most).unwrap_or(i64::MAX);
        let mut deleted = 0;
        for table in PRUNED {
            deleted += self.connection.execute(
                &format!(
                    "DELETE FROM {table} WHERE rowid IN
                         (SELECT rowid FROM {table} WHERE at < ?1 LIMIT ?2)"
                ),
                params![before, most],
            )?;
        }
        Ok(deleted)
    }

    /// Record where `device` is, in whole degrees.
    pub fn receiver_place(&self, device: &str, latitude: i64, longitude: i64) -> Result<()> {
        self.set_meta(RECEIVER_PLACE, &format!("{device} {latitude} {longitude}"))
    }

    /// Record how many days of rows are kept, for the view; 0 keeps all.
    pub fn retention_days(&self, days: u64) -> Result<()> {
        self.set_meta(RETENTION_DAYS, &days.to_string())
    }

    /// Record the NTP Pool's scores not already recorded, and the
    /// address they are of.
    /// Record the addresses the NTP Pool knows this server by, whose
    /// scores are fetched.
    pub fn pool_addresses(&self, addresses: &[String]) -> Result<()> {
        self.set_meta(POOL_ADDRESSES, &addresses.join(","))
    }

    pub fn pool_scores(&self, address: &str, scores: &[PoolScore]) -> Result<()> {
        let mut insert = self.connection.prepare(
            "INSERT OR IGNORE INTO pool_score (address, at, score, step, offset)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for score in scores {
            insert.execute(params![
                address,
                to_stored(score.at)?,
                score.score,
                score.step,
                score.offset
            ])?;
        }
        Ok(())
    }

    /// Record `device`'s satellites by constellation as of `at`.
    pub fn gnss_constellations(
        &self,
        at: Timestamp,
        device: &str,
        constellations: &[GnssConstellation],
    ) -> Result<()> {
        let at = to_stored(at)?;
        let mut insert = self.connection.prepare(
            "INSERT INTO gnss_constellation (at, device, constellation, seen, used, snr_mean,
                 snr_used_mean)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for c in constellations {
            insert.execute(params![
                at,
                device,
                c.name,
                stored_count(c.seen),
                stored_count(c.used),
                c.snr_mean,
                c.snr_used_mean
            ])?;
        }
        Ok(())
    }

    /// Record chronyd's server counters as of `at`.
    pub fn server_stats(&self, at: Timestamp, stats: &ServerStats) -> Result<()> {
        let n = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
        self.connection.execute(
            "INSERT INTO server_stats (at, ntp_received, ntp_dropped, command_received,
                 command_dropped, log_dropped, nts_ke_accepted, nts_ke_dropped,
                 ntp_authenticated, ntp_interleaved, responses_sent)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                to_stored(at)?,
                n(stats.ntp_received),
                n(stats.ntp_dropped),
                n(stats.command_received),
                n(stats.command_dropped),
                n(stats.log_dropped),
                n(stats.nts_ke_accepted),
                n(stats.nts_ke_dropped),
                n(stats.ntp_authenticated),
                n(stats.ntp_interleaved),
                stats.responses_sent().map(n)
            ],
        )?;
        Ok(())
    }

    /// Record what gpsd says of `device` as of `at`.
    pub fn gnss(&self, at: Timestamp, device: &str, gnss: &Gnss) -> Result<()> {
        self.connection.execute(
            "INSERT INTO gnss (at, device, mode, status, satellites_used, satellites_seen,
                 gdop, pdop, hdop, vdop, tdop)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                to_stored(at)?,
                device,
                gnss.mode,
                gnss.status,
                gnss.satellites_used,
                gnss.satellites_seen,
                gnss.gdop,
                gnss.pdop,
                gnss.hdop,
                gnss.vdop,
                gnss.tdop
            ],
        )?;
        Ok(())
    }

    /// Record the daemon's view of chronyd as of `at`.
    pub fn status(
        &self,
        at: Timestamp,
        state: ChronydState,
        detail: Option<&str>,
        pid: Option<u32>,
    ) -> Result<()> {
        self.connection.execute(
            "INSERT INTO status (id, polled_at, state, detail, chronyd_pid)
             VALUES (1, ?1, ?2, ?3, ?4)
             ON CONFLICT (id) DO UPDATE SET polled_at = excluded.polled_at,
                 state = excluded.state, detail = excluded.detail,
                 chronyd_pid = excluded.chronyd_pid",
            params![to_stored(at)?, state.name(), detail, pid],
        )?;
        Ok(())
    }

    /// The ID of the source at `source`, recorded if new, its name and
    /// last sighting brought up to date.
    pub fn source(
        &self,
        at: Timestamp,
        source: Address,
        reference_id: ReferenceId,
        mode: SourceMode,
        name: Option<&str>,
    ) -> Result<i64> {
        let at = to_stored(at)?;
        Ok(self.connection.query_row(
            "INSERT INTO source (address, reference_id, mode, name, first_seen, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT (address) DO UPDATE SET reference_id = excluded.reference_id,
                 mode = excluded.mode, name = COALESCE(excluded.name, source.name),
                 last_seen = excluded.last_seen
             RETURNING id",
            params![address(source), reference_id.0, text::mode(mode), name, at],
            |row| row.get(0),
        )?)
    }

    /// A clock update, or the daemon's first read.  A restart's first
    /// read of what the last row recorded is ignored: of its reference
    /// time, or of its update, the same last offset, RMS offset and
    /// reference, which only an update changes (`updated`, chronymond's
    /// `collect.rs`), its reference time moved by slews since
    /// (`handle_slew`, chrony 4.8 `reference.c:175`).  A read of
    /// chronyd unsynchronized is no update, nor is one of it on its
    /// local reference, which is never ignored: each run's marks when
    /// chronyd was on it.
    pub fn tracking(&self, at: Timestamp, t: &Tracking) -> Result<()> {
        let local = t.reference_id == ReferenceId::LOCAL;
        let update = t.reference_time != Timestamp::UNIX_EPOCH && !local;
        let values = tracking_values(at, t)?
            .into_iter()
            .chain([update, local].map(|b| Value::Integer(i64::from(b))));
        self.connection.execute(
            &format!(
                "INSERT INTO tracking ({TRACKING_COLUMNS})
                 SELECT {TRACKING_PARAMETERS}
                 WHERE ?17 OR NOT EXISTS (SELECT 1 FROM ({LAST_TRACKING}) AS last
                     WHERE last.reference_time = ?2
                         OR (?16 AND last.reference_id = ?3 AND last.last_offset = ?8
                             AND last.rms_offset = ?9))"
            ),
            params_from_iter(values),
        )?;
        Ok(())
    }

    /// What `tracking` now says, in place of what it said before.
    pub fn tracking_report(&self, at: Timestamp, t: &Tracking) -> Result<()> {
        self.connection.execute(
            &format!(
                "INSERT OR REPLACE INTO tracking_report (id, {TRACKING_COLUMNS})
                 VALUES (1, {TRACKING_PARAMETERS})"
            ),
            params_from_iter(tracking_values(at, t)?),
        )?;
        Ok(())
    }

    /// What `sources` now says of a source, in place of what it said
    /// before: its sample's columns NULL while it has none.
    pub fn source_report(&self, at: Timestamp, source_id: i64, s: &SourceData) -> Result<()> {
        let sample = s.since_sample.is_some();
        let sample_time = sample_time(at, s)?.map(to_stored).transpose()?;
        self.connection.execute(
            "INSERT INTO source_report (source_id, at, poll, stratum, state, reachability,
                 sample_time, latest_measurement, original_latest_measurement,
                 latest_measurement_error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (source_id) DO UPDATE SET at = excluded.at, poll = excluded.poll,
                 stratum = excluded.stratum, state = excluded.state,
                 reachability = excluded.reachability, sample_time = excluded.sample_time,
                 latest_measurement = excluded.latest_measurement,
                 original_latest_measurement = excluded.original_latest_measurement,
                 latest_measurement_error = excluded.latest_measurement_error",
            params![
                source_id,
                to_stored(at)?,
                s.poll,
                s.stratum,
                text::state(s.state),
                s.reachability,
                sample_time,
                sample.then(|| s.latest_measurement.get()),
                sample.then(|| s.original_latest_measurement.get()),
                sample.then(|| s.latest_measurement_error.get()),
            ],
        )?;
        Ok(())
    }

    /// A source's new sample, from `sources`.  A source with no sample
    /// yet has none to record.
    pub fn source_sample(&self, at: Timestamp, source_id: i64, s: &SourceData) -> Result<()> {
        let Some(sample_time) = sample_time(at, s)? else {
            return Ok(());
        };
        self.connection.execute(
            "INSERT INTO source_sample (at, source_id, sample_time, poll, stratum, state,
                 reachability, latest_measurement, original_latest_measurement,
                 latest_measurement_error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                to_stored(at)?,
                source_id,
                to_stored(sample_time)?,
                s.poll,
                s.stratum,
                text::state(s.state),
                s.reachability,
                s.latest_measurement.get(),
                s.original_latest_measurement.get(),
                s.latest_measurement_error.get(),
            ],
        )?;
        Ok(())
    }

    /// A change in a source's regression, from `sourcestats`.
    pub fn source_stats(&self, at: Timestamp, source_id: i64, s: &SourceStats) -> Result<()> {
        self.connection.execute(
            "INSERT INTO source_stats (at, source_id, samples, runs, span, standard_deviation,
                 residual_frequency, skew, estimated_offset, estimated_offset_error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                to_stored(at)?,
                source_id,
                s.samples,
                s.runs,
                i64::try_from(s.span.as_secs()).map_err(|_| Error::Timestamp)?,
                s.standard_deviation.get(),
                s.residual_frequency.get(),
                s.skew.get(),
                s.estimated_offset.get(),
                s.estimated_offset_error.get(),
            ],
        )?;
        Ok(())
    }

    /// An NTP source's new valid packet, from `ntpdata`.
    pub fn ntp_sample(&self, at: Timestamp, source_id: i64, n: &NtpData) -> Result<()> {
        self.connection.execute(
            "INSERT INTO ntp_sample (at, source_id, offset, peer_delay, peer_dispersion,
                 response_time, jitter_asymmetry, root_delay, root_dispersion, stratum, poll,
                 precision, leap, reference_id, reference_time, tests, interleaved,
                 authenticated, total_transmitted, total_received, total_valid, total_good)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                 ?17, ?18, ?19, ?20, ?21, ?22)",
            params![
                to_stored(at)?,
                source_id,
                n.offset.get(),
                n.peer_delay.get(),
                n.peer_dispersion.get(),
                n.response_time.get(),
                n.jitter_asymmetry,
                n.root_delay.get(),
                n.root_dispersion.get(),
                n.stratum,
                n.poll,
                n.precision,
                n.leap,
                n.reference_id.0,
                to_stored(n.reference_time)?,
                n.tests,
                n.interleaved,
                n.authenticated,
                n.total_transmitted,
                n.total_received,
                n.total_valid,
                n.total_good,
            ],
        )?;
        Ok(())
    }

    /// A change in how selection treats a source, from `selectdata`.
    pub fn selection(&self, at: Timestamp, source_id: i64, s: &SelectData) -> Result<()> {
        self.connection.execute(
            "INSERT INTO selection (at, source_id, state, authenticated, leap,
                 configured_options, effective_options, score, low_limit, high_limit)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                to_stored(at)?,
                source_id,
                s.state.to_string(),
                s.authenticated,
                text::leap(s.leap),
                text::options(s.configured_options),
                text::options(s.effective_options),
                s.score,
                s.low_limit.get(),
                s.high_limit.get(),
            ],
        )?;
        Ok(())
    }

    /// A line of one of chronyd's logs.  Whether it was new: a line
    /// already read, from a file read again, is not.
    pub fn log_line(&self, line: &Line) -> Result<bool> {
        let inserted = match line {
            Line::Tracking(t) => self.connection.execute(
                "INSERT OR IGNORE INTO log_tracking (at, reference, stratum, frequency, skew,
                     offset, leap, combined_sources, offset_sd, remaining_correction,
                     root_delay, root_dispersion, max_error)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    to_stored(t.at)?,
                    t.reference,
                    t.stratum,
                    t.frequency,
                    t.skew,
                    t.offset,
                    t.leap.to_string(),
                    t.combined_sources,
                    t.offset_sd,
                    t.remaining_correction,
                    t.root_delay,
                    t.root_dispersion,
                    t.max_error,
                ],
            )?,
            Line::Measurement(m) => self.connection.execute(
                "INSERT OR IGNORE INTO log_measurement (at, source, leap, stratum, tests,
                     local_poll, remote_poll, score, offset, peer_delay, peer_dispersion,
                     root_delay, root_dispersion, reference_id, mode, interleaved,
                     transmit_timestamp_source, receive_timestamp_source)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                     ?16, ?17, ?18)",
                params![
                    to_stored(m.at)?,
                    m.source,
                    m.leap.to_string(),
                    m.stratum,
                    m.tests,
                    m.local_poll,
                    m.remote_poll,
                    m.score,
                    m.offset,
                    m.peer_delay,
                    m.peer_dispersion,
                    m.root_delay,
                    m.root_dispersion,
                    m.reference_id,
                    m.mode,
                    m.interleaved,
                    m.transmit_timestamp_source.to_string(),
                    m.receive_timestamp_source.to_string(),
                ],
            )?,
            Line::Statistics(s) => self.connection.execute(
                "INSERT OR IGNORE INTO log_statistics (at, source, standard_deviation,
                     estimated_offset, offset_sd, residual_frequency, skew, stress, samples,
                     best_start, runs, asymmetry)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    to_stored(s.at)?,
                    s.source,
                    s.standard_deviation,
                    s.estimated_offset,
                    s.offset_sd,
                    s.residual_frequency,
                    s.skew,
                    s.stress,
                    s.samples,
                    s.best_start,
                    s.runs,
                    s.asymmetry,
                ],
            )?,
            Line::Refclock(c) => self.connection.execute(
                "INSERT OR IGNORE INTO refclock_sample (at, reference, driver_polls, leap,
                     pulse, raw_offset, cooked_offset, dispersion)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    to_stored(c.at)?,
                    c.reference,
                    c.driver_polls,
                    c.leap.to_string(),
                    c.pulse,
                    c.raw_offset,
                    c.cooked_offset,
                    c.dispersion,
                ],
            )?,
            Line::Tempcomp(t) => self.connection.execute(
                "INSERT OR IGNORE INTO tempcomp_sample (at, temperature, compensation)
                 VALUES (?1, ?2, ?3)",
                params![to_stored(t.at)?, t.temperature, t.compensation],
            )?,
        };
        Ok(inserted > 0)
    }

    /// How far the log file `id` was read.
    pub fn log_file(&self, id: FileId) -> Result<Option<LogFile>> {
        let found: Option<(i64, i64, Vec<u8>, bool)> = self
            .connection
            .query_row(
                "SELECT length, read, fingerprint, rejected FROM log_file WHERE inode = ?1",
                params![stored_u64(id.inode)?],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        found
            .map(|(length, read, fingerprint, rejected)| {
                Ok(LogFile {
                    length: loaded_u64(length)?,
                    read: loaded_u64(read)?,
                    fingerprint,
                    rejected,
                })
            })
            .transpose()
    }

    /// Record how far the log file `id`, now at `path`, was read.
    pub fn set_log_file(&self, id: FileId, path: &str, file: &LogFile) -> Result<()> {
        self.connection.execute(
            "INSERT INTO log_file (inode, path, length, read, fingerprint, rejected)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (inode) DO UPDATE SET path = excluded.path,
                 length = excluded.length, read = excluded.read,
                 fingerprint = excluded.fingerprint, rejected = excluded.rejected",
            params![
                stored_u64(id.inode)?,
                path,
                stored_u64(file.length)?,
                stored_u64(file.read)?,
                file.fingerprint,
                file.rejected,
            ],
        )?;
        Ok(())
    }

    /// Something that happened.
    pub fn event(
        &self,
        at: Timestamp,
        kind: EventKind,
        source_id: Option<i64>,
        detail: Option<&str>,
    ) -> Result<()> {
        self.connection.execute(
            "INSERT INTO event (at, kind, source_id, detail) VALUES (?1, ?2, ?3, ?4)",
            params![to_stored(at)?, kind.name(), source_id, detail],
        )?;
        self.event.set(true);
        Ok(())
    }

    /// chronyd's reference changing from `before`'s to `now`'s.
    pub fn reference_change(&self, at: Timestamp, before: &Tracking, now: &Tracking) -> Result<()> {
        let detail = text::reference_change(before, now);
        self.event(at, EventKind::ReferenceChange, None, Some(&detail))
    }

    /// chronyd's leap status changing from `before` to `now`.
    pub fn leap_change(&self, at: Timestamp, before: Leap, now: Leap) -> Result<()> {
        let detail = text::leap_change(before, now);
        self.event(at, EventKind::LeapChange, None, Some(&detail))
    }
}

#[cfg(test)]
mod tests {
    use chronymon::units::Ppm;
    use chronymon::units::Seconds;
    use chronymon_control::report::SourceState;

    use super::*;
    use crate::schema::APPLIANCE_SOURCES;
    use crate::schema::APPLIANCE_TIMING;
    use crate::schema::COUNTRIES;
    use crate::schema::GNSS;
    use crate::schema::HEALTH;
    use crate::schema::POLL_INTERVAL;
    use crate::schema::POOL_BY_ADDRESS;
    use crate::schema::PULSE_INDEX;
    use crate::schema::SERVER_STATS;
    use crate::schema::SKY;

    fn schema_version(log: &Log) -> i64 {
        log.connection
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .expect("a version")
    }

    #[test]
    fn a_failed_write_leaves_nothing_and_the_next_commits() {
        let mut log = Log::in_memory().expect("opened");
        let events = |log: &Log| -> i64 {
            log.connection
                .query_row("SELECT COUNT(*) FROM event", [], |row| row.get(0))
                .expect("a count")
        };
        let failed = log.write(|batch| {
            batch.event(Timestamp::UNIX_EPOCH, EventKind::DaemonStart, None, None)?;
            Err::<(), _>(Error::Timestamp)
        });
        assert!(matches!(failed, Err(Error::Timestamp)));
        assert_eq!(events(&log), 0);
        assert!(log.connection.is_autocommit());
        log.write(|batch| batch.event(Timestamp::UNIX_EPOCH, EventKind::DaemonStart, None, None))
            .expect("written");
        assert_eq!(events(&log), 1);
        assert!(log.connection.is_autocommit());
    }

    #[test]
    fn refuses_to_write_inside_an_open_transaction() {
        let mut log = Log::in_memory().expect("opened");
        log.connection.execute_batch("BEGIN").expect("begun");
        assert!(matches!(
            log.write(|batch| batch.poll_interval(Timestamp::UNIX_EPOCH, 1.0)),
            Err(Error::Unfinished)
        ));
    }

    fn start(batch: &Batch<'_>) -> Result<()> {
        batch.event(Timestamp::UNIX_EPOCH, EventKind::DaemonStart, None, None)
    }

    fn events(connection: &Connection) -> i64 {
        connection
            .query_row("SELECT COUNT(*) FROM event", [], |row| row.get(0))
            .expect("a count")
    }

    #[test]
    fn a_batch_commits_its_writes_at_once_but_a_failed_one() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-batch-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        let mut log = Log::open(&path).expect("created");
        let reader = Connection::open(&path).expect("a reader");
        log.begin().expect("begun");
        log.write(start).expect("written");
        let failed = log.write(|batch| {
            start(batch)?;
            Err::<(), _>(Error::Timestamp)
        });
        assert!(matches!(failed, Err(Error::Timestamp)));
        log.write(start).expect("written");
        assert_eq!(events(&reader), 0, "seen before the commit");
        assert!(matches!(log.begin(), Err(Error::Unfinished)));
        assert!(log.take_event());
        assert!(!log.take_event());
        log.commit().expect("committed");
        assert_eq!(events(&reader), 2);
        assert!(log.connection.is_autocommit());
        log.commit().expect("none to commit");
    }

    #[test]
    fn a_batch_sqlite_ended_is_lost() {
        let mut log = Log::in_memory().expect("opened");
        // As SQLite ends one after a full disk, between writes and in one.
        log.begin().expect("begun");
        log.write(start).expect("written");
        log.connection.execute_batch("ROLLBACK").expect("ended");
        assert!(matches!(log.write(start), Err(Error::BatchLost(_))));
        log.begin().expect("begun");
        let lost = log.write(|batch| {
            start(batch)?;
            batch.connection.execute_batch("ROLLBACK")?;
            Err::<(), _>(Error::Timestamp)
        });
        assert!(
            matches!(&lost, Err(Error::BatchLost(cause)) if cause == "timestamp out of range"),
            "{lost:?}"
        );
        log.begin().expect("begun");
        log.connection.execute_batch("ROLLBACK").expect("ended");
        assert!(matches!(log.commit(), Err(Error::BatchLost(_))));
        assert_eq!(events(&log.connection), 0);
        // Outside a batch, writes go on.
        log.write(start).expect("written");
        assert_eq!(events(&log.connection), 1);
    }

    #[test]
    fn creates_and_reopens() {
        let directory = std::env::temp_dir().join(format!("chronymon-log-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        assert_eq!(schema_version(&Log::open(&path).expect("created")), VERSION);
        assert_eq!(
            schema_version(&Log::open(&path).expect("reopened")),
            VERSION
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn starts_an_older_databases_tempcomp_readings_at_its_first_daemon_start() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v8-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let since = |log: &Log| -> Option<String> {
            log.connection
                .query_row(
                    "SELECT value FROM meta WHERE key = ?1",
                    params![TEMPCOMP_SINCE],
                    |row| row.get(0),
                )
                .optional()
                .expect("read")
        };
        let at = |second: i64| Timestamp::new(1_800_000_000 + second, 0).expect("in range");
        // Each: a line recorded, a start already, and what it starts at.
        for (line, already, expected) in [
            (
                true,
                None,
                Some(to_stored(at(10)).expect("in range").to_string()),
            ),
            (false, None, None),
            (true, Some("7"), Some("7".to_owned())),
        ] {
            let _ = std::fs::remove_file(&path);
            {
                let mut log = Log::open(&path).expect("created");
                log.write(|batch| {
                    batch.event(at(10), EventKind::DaemonStart, None, None)?;
                    batch.event(at(20), EventKind::DaemonStart, None, None)?;
                    if line {
                        batch.set_meta(TEMPCOMP, "/sys/temp\t30\t0 0 0 0")?;
                    }
                    Ok(())
                })
                .expect("written");
                log.connection
                    .execute("DELETE FROM meta WHERE key = ?1", params![TEMPCOMP_SINCE])
                    .expect("deleted");
                if let Some(already) = already {
                    log.write(|batch| batch.set_meta(TEMPCOMP_SINCE, already))
                        .expect("written");
                }
                log.connection
                    .execute_batch("UPDATE meta SET value = '8' WHERE key = 'schema_version';")
                    .expect("downgraded");
            }
            let log = Log::open(&path).expect("migrated");
            assert_eq!(schema_version(&log), VERSION);
            assert_eq!(since(&log), expected);
        }
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn adds_the_pulse_index_to_schema_9() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v9-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let log = Log::open(&path).expect("created");
            log.connection
                .execute_batch(
                    "DROP INDEX refclock_sample_pulse;
                     UPDATE meta SET value = '9' WHERE key = 'schema_version';",
                )
                .expect("downgraded");
        }
        let log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        const { assert!(VERSION >= PULSE_INDEX) };
        let indexed: i64 = log
            .connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'refclock_sample_pulse'",
                [],
                |row| row.get(0),
            )
            .expect("a count");
        assert_eq!(indexed, 1);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn adds_poll_interval_to_schema_7() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v7-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let log = Log::open(&path).expect("created");
            log.connection
                .execute_batch(
                    "DROP TABLE poll_interval;
                     UPDATE meta SET value = '7' WHERE key = 'schema_version';",
                )
                .expect("downgraded");
        }
        let mut log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        const { assert!(VERSION >= POLL_INTERVAL) };
        log.write(|batch| batch.poll_interval(Timestamp::UNIX_EPOCH, 1.0))
            .expect("written");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn adds_local_clients_to_schema_12() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v12-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let log = Log::open(&path).expect("created");
            // Schema 12's client tables, and none of 13's new ones.
            log.connection
                .execute_batch(
                    "DROP TABLE client_counts; DROP TABLE client_top;
                     DROP TABLE gnss_satellite; DROP TABLE pool_monitor;
                     CREATE TABLE client_counts (at INTEGER NOT NULL, clients INTEGER NOT NULL,
                         ipv4 INTEGER NOT NULL, ipv6 INTEGER NOT NULL, active INTEGER NOT NULL,
                         window INTEGER NOT NULL) STRICT;
                     CREATE TABLE client_top (rank INTEGER PRIMARY KEY, at INTEGER NOT NULL,
                         address TEXT NOT NULL, ntp_hits INTEGER NOT NULL,
                         ntp_drops INTEGER NOT NULL, interval INTEGER, last_ago INTEGER) STRICT;
                     INSERT INTO client_counts VALUES (1, 5, 4, 1, 3, 300);
                     UPDATE meta SET value = '12' WHERE key = 'schema_version';",
                )
                .expect("downgraded");
        }
        let mut log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        const { assert!(VERSION >= SKY) };
        let old: Option<i64> = log
            .connection
            .query_row("SELECT local FROM client_counts", [], |row| row.get(0))
            .expect("the old row");
        assert_eq!(old, None, "not counted then");
        let counts = ClientCounts {
            clients: 3,
            ipv4: 2,
            ipv6: 1,
            active: 2,
            window: 300,
            local: 1,
            local_active: 1,
        };
        let top = [TopClient {
            address: "10.0.0.2".to_owned(),
            ntp_hits: 9,
            ntp_drops: 0,
            interval: Some(4),
            last_ago: Some(1),
            local: true,
        }];
        let satellite = GnssSatellite {
            constellation: "GPS".to_owned(),
            svid: 5,
            azimuth: Some(120.0),
            elevation: Some(45.0),
            snr: Some(40.0),
            used: true,
        };
        let monitor = PoolMonitor {
            id: 24,
            name: "recentmedian".to_owned(),
            kind: "score".to_owned(),
            status: "active".to_owned(),
            score: Some(20.0),
            avg_rtt: None,
            at: Some(Timestamp::UNIX_EPOCH),
            offset: None,
            rtt: None,
        };
        log.write(|batch| {
            batch.clients(Timestamp::UNIX_EPOCH, &counts, &top)?;
            batch.gnss_satellites(Timestamp::UNIX_EPOCH, "/dev/ttyAMA0", &[satellite])?;
            batch.pool_monitors("192.0.2.9", std::slice::from_ref(&monitor))?;
            batch.pool_monitors("192.0.2.9", &[monitor])
        })
        .expect("written");
        let count = |table: &str| -> i64 {
            log.connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("a count")
        };
        assert_eq!((count("pool_monitor"), count("gnss_satellite")), (1, 1));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn prunes_old_measurements_a_little_at_a_time() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-prune-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        let mut log = Log::open(&path).expect("created");
        let health = HostHealth {
            cpu_temperature: None,
            load: [0.0; 3],
            memory_total: None,
            memory_available: None,
            rx_bytes: 0,
            tx_bytes: 0,
        };
        let second = |s: i64| Timestamp::from_second(s).expect("a time");
        log.write(|batch| {
            for s in 0..5 {
                batch.host_health(second(s), &health)?;
            }
            batch.event(second(0), EventKind::GpsdUp, None, None)
        })
        .expect("written");
        let deleted = log
            .write(|batch| batch.prune(second(3), 2))
            .expect("pruned");
        assert_eq!(deleted, 2);
        let deleted = log
            .write(|batch| batch.prune(second(3), 2))
            .expect("pruned");
        assert_eq!(deleted, 1);
        let count = |table: &str| -> i64 {
            log.connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("a count")
        };
        // The journal is kept.
        assert_eq!((count("host_health"), count("event")), (2, 1));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn keeps_an_older_schemas_pool_scores_under_its_address() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v17-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let log = Log::open(&path).expect("created");
            log.connection
                .execute_batch(
                    "DROP TABLE pool_score;
                     DROP TABLE pool_monitor;
                     CREATE TABLE pool_score (at INTEGER PRIMARY KEY, score REAL NOT NULL,
                         step REAL NOT NULL, offset REAL) STRICT;
                     CREATE TABLE pool_monitor (id INTEGER PRIMARY KEY, name TEXT NOT NULL,
                         type TEXT NOT NULL, status TEXT NOT NULL, score REAL, avg_rtt REAL,
                         at INTEGER, offset REAL, rtt REAL) STRICT;
                     INSERT INTO pool_score VALUES (1800000000000000000, 19.5, 1.0, 0.001);
                     INSERT INTO pool_score VALUES (1800000900000000000, 19.8, 1.0, NULL);
                     INSERT INTO pool_monitor VALUES (7, 'nlams1', 'monitor', 'active', 20.0,
                         5.1, NULL, NULL, NULL);
                     INSERT INTO meta (key, value) VALUES ('pool_address', '2001:db8::10');
                     UPDATE meta SET value = '17' WHERE key = 'schema_version';",
                )
                .expect("downgraded");
        }
        let mut log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        const { assert!(VERSION >= POOL_BY_ADDRESS) };
        let kept: Vec<(String, f64)> = log
            .connection
            .prepare("SELECT address, score FROM pool_score ORDER BY at")
            .expect("a statement")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("read")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert_eq!(
            kept,
            [
                ("2001:db8::10".to_owned(), 19.5),
                ("2001:db8::10".to_owned(), 19.8)
            ]
        );
        let monitor: String = log
            .connection
            .query_row("SELECT address FROM pool_monitor WHERE id = 7", [], |row| {
                row.get(0)
            })
            .expect("read");
        assert_eq!(monitor, "2001:db8::10");
        // Two addresses' scores at the same time, as an appliance's IPv4
        // and IPv6 have.
        let at = Timestamp::from_second(1_800_001_800).expect("a time");
        let score = |s: f64| PoolScore {
            at,
            score: s,
            step: 1.0,
            offset: None,
        };
        log.write(|batch| {
            batch.pool_scores("192.0.2.11", &[score(20.0)])?;
            batch.pool_scores("2001:db8::11", &[score(18.0)])
        })
        .expect("written");
        let at_once: i64 = log
            .connection
            .query_row(
                "SELECT COUNT(*) FROM pool_score WHERE at = ?1",
                [to_stored(at).expect("stored")],
                |row| row.get(0),
            )
            .expect("read");
        assert_eq!(at_once, 2);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn adds_appliance_sources_to_schema_16() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v16-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let log = Log::open(&path).expect("created");
            log.connection
                .execute_batch(
                    "DROP TABLE appliance_source;
                     UPDATE meta SET value = '16' WHERE key = 'schema_version';",
                )
                .expect("downgraded");
        }
        let mut log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        const { assert!(VERSION >= APPLIANCE_SOURCES) };
        let source = ApplianceSource {
            tally: "*".to_owned(),
            remote: "GPSD(0)".to_owned(),
            refid: ".GPS.".to_owned(),
            stratum: Some(7),
            kind: Some("l".to_owned()),
            since: Some(9),
            poll: Some(16),
            reach: Some(0o377),
            delay: Some(0.0),
            offset: Some(-0.032_921_4),
            jitter: Some(0.010_564_4),
        };
        log.write(|batch| {
            batch.appliance_sources(
                Timestamp::from_second(1_800_000_000).expect("a time"),
                "ntp1",
                std::slice::from_ref(&source),
            )
        })
        .expect("written");
        let reach: i64 = log
            .connection
            .query_row("SELECT reach FROM appliance_source", [], |row| row.get(0))
            .expect("read");
        assert_eq!(reach, 255);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn adds_timing_columns_to_schema_15s_appliance() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v15-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let mut log = Log::open(&path).expect("created");
            log.write(|batch| {
                batch.appliance(
                    Timestamp::from_second(1_800_000_000).expect("a time"),
                    &ApplianceStatus {
                        name: "ntp1".to_owned(),
                        stratum: Some(1),
                        ..ApplianceStatus::default()
                    },
                )
            })
            .expect("written");
            let columns: String = APPLIANCE_TIMING_COLUMNS
                .lines()
                .filter_map(|line| {
                    line.trim()
                        .strip_prefix("ALTER TABLE appliance ADD COLUMN ")
                })
                .map(|rest| {
                    let column = rest.split_whitespace().next().expect("a column");
                    format!("ALTER TABLE appliance DROP COLUMN {column};")
                })
                .collect();
            log.connection
                .execute_batch(&format!(
                    "{columns} UPDATE meta SET value = '15' WHERE key = 'schema_version';"
                ))
                .expect("downgraded");
        }
        let mut log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        const { assert!(VERSION >= APPLIANCE_TIMING) };
        log.write(|batch| {
            batch.watched_appliance("ntp1")?;
            batch.appliance(
                Timestamp::from_second(1_800_000_060).expect("a time"),
                &ApplianceStatus {
                    name: "ntp1".to_owned(),
                    pps_gps_stddev: Some(4.26e-9),
                    ptp_state: Some("MASTER".to_owned()),
                    clients_v6: Some(12),
                    ..ApplianceStatus::default()
                },
            )
        })
        .expect("written");
        let (old, new): (Option<f64>, Option<f64>) = log
            .connection
            .query_row(
                "SELECT MIN(pps_gps_stddev), MAX(pps_gps_stddev) FROM appliance",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read");
        assert_eq!((old, new), (Some(4.26e-9), Some(4.26e-9)));
        let nulls: i64 = log
            .connection
            .query_row(
                "SELECT COUNT(*) FROM appliance WHERE ptp_state IS NULL",
                [],
                |row| row.get(0),
            )
            .expect("read");
        assert_eq!(nulls, 1);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn adds_appliances_to_schema_14() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v14-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let log = Log::open(&path).expect("created");
            log.connection
                .execute_batch(
                    "DROP TABLE appliance;
                     UPDATE meta SET value = '14' WHERE key = 'schema_version';",
                )
                .expect("downgraded");
        }
        let mut log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        const { assert!(VERSION >= APPLIANCES) };
        let at = Timestamp::from_second(1_800_000_000).expect("a time");
        log.write(|batch| {
            batch.appliance(
                at,
                &ApplianceStatus {
                    name: "ntp1".to_owned(),
                    model: Some("NTP390".to_owned()),
                    stratum: Some(1),
                    ..ApplianceStatus::default()
                },
            )?;
            batch.appliance(
                at,
                &ApplianceStatus {
                    name: "ntp2".to_owned(),
                    error: Some("timed out".to_owned()),
                    ..ApplianceStatus::default()
                },
            )
        })
        .expect("written");
        let count: i64 = log
            .connection
            .query_row("SELECT count(*) FROM appliance", [], |row| row.get(0))
            .expect("counted");
        assert_eq!(count, 2);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn adds_countries_to_schema_13() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v13-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let log = Log::open(&path).expect("created");
            log.connection
                .execute_batch(
                    "DROP TABLE client_country;
                     UPDATE meta SET value = '13' WHERE key = 'schema_version';",
                )
                .expect("downgraded");
        }
        let mut log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        const { assert!(VERSION >= COUNTRIES) };
        let at = Timestamp::from_second(1_800_000_000).expect("a time");
        let country = |code: &str, clients| ClientCountry {
            country: code.to_owned(),
            clients,
            active: 1,
        };
        log.write(|batch| {
            batch.client_countries(at, &[country("NL", 5), country("DE", 3)], "test")?;
            batch.client_countries(at, &[country("US", 2)], "test")
        })
        .expect("written");
        let count: i64 = log
            .connection
            .query_row("SELECT count(*) FROM client_country", [], |row| row.get(0))
            .expect("counted");
        assert_eq!(count, 1);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn adds_health_to_schema_11() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v11-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let log = Log::open(&path).expect("created");
            log.connection
                .execute_batch(
                    "DROP TABLE host_health; DROP TABLE client_counts;
                     DROP TABLE client_top; DROP TABLE pool_score;
                     DROP TABLE gnss_constellation; DROP TABLE gnss_satellite;
                     DROP TABLE pool_monitor;
                     UPDATE meta SET value = '11' WHERE key = 'schema_version';",
                )
                .expect("downgraded");
        }
        let mut log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        const { assert!(VERSION >= HEALTH) };
        let health = HostHealth {
            cpu_temperature: Some(51.5),
            load: [0.2, 0.1, 0.05],
            memory_total: Some(8),
            memory_available: Some(4),
            rx_bytes: 10,
            tx_bytes: 20,
        };
        let counts = ClientCounts {
            clients: 3,
            ipv4: 2,
            ipv6: 1,
            active: 1,
            window: 300,
            local: 0,
            local_active: 0,
        };
        let top = [TopClient {
            address: "192.0.2.1".to_owned(),
            ntp_hits: 9,
            ntp_drops: 0,
            interval: Some(6),
            last_ago: Some(4),
            local: false,
        }];
        let score = PoolScore {
            at: Timestamp::UNIX_EPOCH,
            score: 20.0,
            step: 1.0,
            offset: None,
        };
        log.write(|batch| {
            batch.host_health(Timestamp::UNIX_EPOCH, &health)?;
            batch.clients(Timestamp::UNIX_EPOCH, &counts, &top)?;
            batch.clients(Timestamp::UNIX_EPOCH, &counts, &top)?;
            batch.gnss_constellations(
                Timestamp::UNIX_EPOCH,
                "/dev/ttyACM0",
                &[GnssConstellation {
                    name: "Galileo".to_owned(),
                    seen: 8,
                    used: 6,
                    snr_mean: Some(38.5),
                    snr_used_mean: Some(41.0),
                }],
            )?;
            batch.pool_scores("192.0.2.9", &[score, score])
        })
        .expect("written");
        let count = |table: &str| -> i64 {
            log.connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("a count")
        };
        // The top replaced, the score once.
        assert_eq!((count("client_top"), count("pool_score")), (1, 1));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn adds_server_stats_to_schema_10() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v10-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let log = Log::open(&path).expect("created");
            log.connection
                .execute_batch(
                    "DROP TABLE server_stats;
                     UPDATE meta SET value = '10' WHERE key = 'schema_version';",
                )
                .expect("downgraded");
        }
        let mut log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        const { assert!(VERSION >= SERVER_STATS) };
        let stats = ServerStats {
            ntp_received: 5,
            ..ServerStats::default()
        };
        log.write(|batch| batch.server_stats(Timestamp::UNIX_EPOCH, &stats))
            .expect("written");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn adds_gnss_to_schema_6() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v6-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let log = Log::open(&path).expect("created");
            log.connection
                .execute_batch(
                    "DROP TABLE gnss;
                     UPDATE meta SET value = '6' WHERE key = 'schema_version';",
                )
                .expect("downgraded");
        }
        let mut log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        const { assert!(VERSION >= GNSS) };
        let gnss = Gnss {
            mode: 3,
            status: Some(7),
            satellites_used: Some(9),
            satellites_seen: Some(14),
            gdop: Some(2.1),
            pdop: Some(1.8),
            hdop: Some(0.9),
            vdop: Some(1.6),
            tdop: Some(1.0),
        };
        let at = Timestamp::new(1_800_000_000, 0).expect("in range");
        log.write(|batch| batch.gnss(at, "/dev/ttyACM0", &gnss))
            .expect("written");
        let rows: i64 = log
            .connection
            .query_row("SELECT COUNT(*) FROM gnss", [], |row| row.get(0))
            .expect("counted");
        assert_eq!(rows, 1);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn adds_the_log_tables_to_schema_1() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v1-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let log = Log::open(&path).expect("created");
            // Back to schema 1: its tables only.
            log.connection
                .execute_batch(
                    "DROP TABLE log_tracking; DROP TABLE log_measurement;
                     DROP TABLE log_statistics; DROP TABLE refclock_sample;
                     DROP TABLE tempcomp_sample; DROP TABLE log_file;
                     DROP TABLE source_report;
                     UPDATE meta SET value = '1' WHERE key = 'schema_version';",
                )
                .expect("downgraded");
        }
        let mut log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        let at = Timestamp::new(1_800_000_000, 0).expect("in range");
        let line = Line::Tempcomp(crate::chrony_log::TempcompLine {
            at,
            temperature: 41.5,
            compensation: 0.1,
        });
        let (first, again) = log
            .write(|batch| Ok((batch.log_line(&line)?, batch.log_line(&line)?)))
            .expect("written");
        assert!(first && !again);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn adds_the_source_report_to_schema_2() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v2-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let log = Log::open(&path).expect("created");
            log.connection
                .execute_batch(
                    "DROP TABLE source_report;
                     UPDATE meta SET value = '2' WHERE key = 'schema_version';",
                )
                .expect("downgraded");
        }
        let mut log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        let at = Timestamp::new(1_800_000_000, 0).expect("in range");
        let data = SourceData {
            address: Address::ReferenceId(u32::from_be_bytes(*b"PPS\0")),
            poll: 4,
            stratum: 0,
            state: SourceState::Nonselectable,
            mode: SourceMode::Refclock,
            reachability: 0,
            since_sample: None,
            original_latest_measurement: Seconds::new(0.0),
            latest_measurement: Seconds::new(0.0),
            latest_measurement_error: Seconds::new(0.0),
        };
        log.write(|batch| {
            let id = batch.source(at, data.address, ReferenceId(1), data.mode, None)?;
            batch.source_report(at, id, &data)?;
            batch.source_report(at, id, &data)
        })
        .expect("written");
        let (rows, sample_time, measurement): (i64, Option<i64>, Option<f64>) = log
            .connection
            .query_row(
                "SELECT COUNT(*), sample_time, latest_measurement FROM source_report",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("a report");
        assert_eq!((rows, sample_time, measurement), (1, None, None));
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// The names of the database's indexes, but SQLite's own.
    fn indexes(log: &Log) -> Vec<String> {
        let mut statement = log
            .connection
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'index'
                 AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .expect("a statement");
        statement
            .query_map([], |row| row.get(0))
            .expect("indexes")
            .collect::<rusqlite::Result<_>>()
            .expect("indexes")
    }

    #[test]
    fn rebuilds_schema_4s_tracking() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v4-tracking-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        let created = indexes(&Log::open(&path).expect("created"));
        {
            let log = Log::open(&path).expect("reopened");
            // Back to schema 4: `tracking` unique by reference time, no
            // report, and its indexes.
            log.connection
                .execute_batch(
                    "DROP TABLE tracking_report;
                     DROP TABLE tracking;
                     CREATE TABLE tracking (
                         at                   INTEGER NOT NULL,
                         reference_time       INTEGER NOT NULL UNIQUE,
                         reference_id         INTEGER NOT NULL,
                         reference_address    TEXT    NOT NULL,
                         stratum              INTEGER NOT NULL,
                         leap                 TEXT    NOT NULL,
                         current_correction   REAL    NOT NULL,
                         last_offset          REAL    NOT NULL,
                         rms_offset           REAL    NOT NULL,
                         frequency            REAL    NOT NULL,
                         residual_frequency   REAL    NOT NULL,
                         skew                 REAL    NOT NULL,
                         root_delay           REAL    NOT NULL,
                         root_dispersion      REAL    NOT NULL,
                         last_update_interval REAL    NOT NULL
                     ) STRICT;
                     CREATE INDEX tracking_at ON tracking(at);
                     DROP INDEX source_sample_source_time;
                     DROP INDEX source_sample_time;
                     DROP INDEX event_source;
                     DROP INDEX refclock_sample_reference;
                     CREATE INDEX source_sample_source ON source_sample(source_id, at);
                     CREATE INDEX source_sample_at ON source_sample(at);
                     INSERT INTO tracking VALUES
                         (3, 30, 1, '192.0.2.1', 2, 'normal', 0, 0, 0, 0, 0, 0, 0, 0, 0),
                         (1, 10, 1, '192.0.2.1', 2, 'normal', 0, 0, 0, 0, 0, 0, 0, 0, 0),
                         (2, 0, 0, '', 0, 'unsynchronized', 0, 0, 0, 0, 0, 0, 0, 0, 0);
                     UPDATE meta SET value = '4' WHERE key = 'schema_version';",
                )
                .expect("downgraded");
        }
        let mut log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        assert_eq!(indexes(&log), created);
        // Its rows, in the order written.
        let ats: Vec<i64> = {
            let mut statement = log
                .connection
                .prepare("SELECT at FROM tracking ORDER BY rowid")
                .expect("a statement");
            statement
                .query_map([], |row| row.get(0))
                .expect("rows")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };
        assert_eq!(ats, [3, 1, 2]);
        // Unsynchronized a second time, after a clock update, is kept.
        let at = Timestamp::new(1_800_000_000, 0).expect("in range");
        let tracking = Tracking {
            reference_id: ReferenceId(1),
            address: Address::Ip([192, 0, 2, 1].into()),
            stratum: 2,
            leap: Leap::Normal,
            reference_time: at,
            current_correction: Seconds::new(0.0),
            last_offset: Seconds::new(0.0),
            rms_offset: Seconds::new(0.0),
            frequency: Ppm::new(0.0),
            residual_frequency: Ppm::new(0.0),
            skew: Ppm::new(0.0),
            root_delay: Seconds::new(0.0),
            root_dispersion: Seconds::new(0.0),
            last_update_interval: Seconds::new(0.0),
        };
        let unsynchronized = Tracking {
            reference_time: Timestamp::UNIX_EPOCH,
            leap: Leap::Unsynchronized,
            ..tracking
        };
        log.write(|batch| {
            batch.tracking(at, &tracking)?;
            batch.tracking(at, &unsynchronized)?;
            batch.tracking(at, &unsynchronized)
        })
        .expect("written");
        let zeros: i64 = log
            .connection
            .query_row(
                "SELECT COUNT(*) FROM tracking WHERE reference_time = 0",
                [],
                |row| row.get(0),
            )
            .expect("a count");
        assert_eq!(zeros, 2);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn keys_schema_5s_log_files_by_inode() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v5-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        let created = indexes(&Log::open(&path).expect("created"));
        {
            let log = Log::open(&path).expect("reopened");
            // Back to schema 5's `log_file`, by device and inode: inode 7
            // under a device a boot numbered anew, and 9.
            log.connection
                .execute_batch(
                    "DROP TABLE log_file;
                     CREATE TABLE log_file (device INTEGER NOT NULL, inode INTEGER NOT NULL,
                         path TEXT NOT NULL, length INTEGER NOT NULL, read INTEGER NOT NULL,
                         fingerprint BLOB NOT NULL, rejected INTEGER NOT NULL,
                         PRIMARY KEY (device, inode)) STRICT;
                     INSERT INTO log_file VALUES
                         (2049, 7, 'tracking.log.1', 100, 100, x'0a', 0),
                         (2050, 7, 'tracking.log.1', 200, 180, x'0b', 0),
                         (2050, 9, 'tracking.log', 50, 50, x'0c', 1);
                     UPDATE meta SET value = '5' WHERE key = 'schema_version';",
                )
                .expect("downgraded");
        }
        let mut log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        assert_eq!(indexes(&log), created);
        let found = log
            .write(|batch| {
                Ok([
                    batch.log_file(FileId { inode: 7 })?,
                    batch.log_file(FileId { inode: 9 })?,
                ])
            })
            .expect("read");
        // Of inode 7, the row written last.
        assert_eq!(
            found,
            [
                Some(LogFile {
                    length: 200,
                    read: 180,
                    fingerprint: vec![0x0b],
                    rejected: false,
                }),
                Some(LogFile {
                    length: 50,
                    read: 50,
                    fingerprint: vec![0x0c],
                    rejected: true,
                }),
            ]
        );
        let old: i64 = log
            .connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name = 'old_log_file'",
                [],
                |row| row.get(0),
            )
            .expect("a count");
        assert_eq!(old, 0);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn rekeys_the_log_tables_of_schema_3() {
        let directory =
            std::env::temp_dir().join(format!("chronymon-log-v3-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let log = Log::open(&path).expect("created");
            // Back to schema 3's log tables, keyed by part of a line, and
            // its checkpoints by inode alone.
            log.connection
                .execute_batch(
                    "DROP TABLE log_tracking; DROP TABLE log_measurement;
                     DROP TABLE log_statistics; DROP TABLE refclock_sample;
                     DROP TABLE tempcomp_sample; DROP TABLE log_file;
                     CREATE TABLE log_tracking (at INTEGER NOT NULL, reference TEXT NOT NULL,
                         stratum INTEGER NOT NULL, frequency REAL NOT NULL, skew REAL NOT NULL,
                         offset REAL NOT NULL, leap TEXT NOT NULL,
                         combined_sources INTEGER NOT NULL, offset_sd REAL NOT NULL,
                         remaining_correction REAL NOT NULL, root_delay REAL NOT NULL,
                         root_dispersion REAL NOT NULL, max_error REAL NOT NULL,
                         UNIQUE (at, reference, offset, frequency)) STRICT;
                     CREATE TABLE log_measurement (at INTEGER NOT NULL, source TEXT NOT NULL,
                         leap TEXT NOT NULL, stratum INTEGER NOT NULL, tests INTEGER NOT NULL,
                         local_poll INTEGER NOT NULL, remote_poll INTEGER NOT NULL,
                         score REAL NOT NULL, offset REAL NOT NULL, peer_delay REAL NOT NULL,
                         peer_dispersion REAL NOT NULL, root_delay REAL NOT NULL,
                         root_dispersion REAL NOT NULL, reference_id INTEGER NOT NULL,
                         mode INTEGER NOT NULL, interleaved INTEGER NOT NULL,
                         transmit_timestamp_source TEXT NOT NULL,
                         receive_timestamp_source TEXT NOT NULL,
                         UNIQUE (at, source, offset, peer_delay)) STRICT;
                     CREATE INDEX log_measurement_source ON log_measurement(source, at);
                     CREATE TABLE log_statistics (at INTEGER NOT NULL, source TEXT NOT NULL,
                         standard_deviation REAL NOT NULL, estimated_offset REAL NOT NULL,
                         offset_sd REAL NOT NULL, residual_frequency REAL NOT NULL,
                         skew REAL NOT NULL, stress REAL NOT NULL, samples INTEGER NOT NULL,
                         best_start INTEGER NOT NULL, runs INTEGER NOT NULL,
                         asymmetry REAL NOT NULL,
                         UNIQUE (at, source, samples, estimated_offset)) STRICT;
                     CREATE INDEX log_statistics_source ON log_statistics(source, at);
                     CREATE TABLE refclock_sample (at INTEGER NOT NULL, reference TEXT NOT NULL,
                         driver_polls INTEGER, leap TEXT NOT NULL, pulse INTEGER,
                         raw_offset REAL, cooked_offset REAL NOT NULL,
                         dispersion REAL NOT NULL,
                         UNIQUE (at, reference, cooked_offset)) STRICT;
                     CREATE TABLE tempcomp_sample (at INTEGER NOT NULL,
                         temperature REAL NOT NULL, compensation REAL NOT NULL,
                         UNIQUE (at, temperature, compensation)) STRICT;
                     CREATE TABLE log_file (inode INTEGER PRIMARY KEY, path TEXT NOT NULL,
                         length INTEGER NOT NULL, read INTEGER NOT NULL) STRICT;
                     INSERT INTO refclock_sample VALUES (1, 'PPS', 0, 'N', 1, 1e-6, 1e-6, 1e-9);
                     INSERT INTO log_file VALUES (7, 'refclocks.log', 100, 100);
                     UPDATE meta SET value = '3' WHERE key = 'schema_version';",
                )
                .expect("downgraded");
        }
        let mut log = Log::open(&path).expect("migrated");
        assert_eq!(schema_version(&log), VERSION);
        let count = |log: &Log, sql: &str| -> i64 {
            log.connection
                .query_row(sql, [], |row| row.get(0))
                .expect("a count")
        };
        assert_eq!(count(&log, "SELECT COUNT(*) FROM refclock_sample"), 1);
        // Every file to be read again, under the new keys.
        assert_eq!(count(&log, "SELECT COUNT(*) FROM log_file"), 0);
        assert_eq!(
            count(
                &log,
                "SELECT COUNT(*) FROM sqlite_schema WHERE name LIKE 'old_%'"
            ),
            0
        );
        // The filtered sample schema 3 took for the raw one.
        let filtered = Line::Refclock(crate::chrony_log::RefclockLine {
            at: Timestamp::new(0, 1).expect("in range"),
            reference: "PPS".to_owned(),
            driver_polls: None,
            leap: 'N',
            pulse: None,
            raw_offset: None,
            cooked_offset: 1e-6,
            dispersion: 1e-9,
        });
        assert!(
            log.write(|batch| batch.log_line(&filtered))
                .expect("written")
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn keys_a_refclock_line_whole() {
        let mut log = Log::in_memory().expect("a database");
        let raw = crate::chrony_log::RefclockLine {
            at: Timestamp::new(1_800_000_000, 123_000).expect("in range"),
            reference: "PPS".to_owned(),
            driver_polls: Some(0),
            leap: 'N',
            pulse: Some(true),
            raw_offset: Some(1e-6),
            cooked_offset: 1e-6,
            dispersion: 1e-9,
        };
        let filtered = Line::Refclock(crate::chrony_log::RefclockLine {
            driver_polls: None,
            pulse: None,
            raw_offset: None,
            ..raw.clone()
        });
        let raw = Line::Refclock(raw);
        let written = log
            .write(|batch| {
                Ok([
                    batch.log_line(&raw)?,
                    batch.log_line(&filtered)?,
                    batch.log_line(&raw)?,
                    batch.log_line(&filtered)?,
                ])
            })
            .expect("written");
        assert_eq!(written, [true, true, false, false]);
    }

    #[test]
    fn records_where_a_log_file_was_read() {
        let mut log = Log::in_memory().expect("a database");
        let id = FileId { inode: 7 };
        let file = LogFile {
            length: 120,
            read: 100,
            fingerprint: b"line\n".to_vec(),
            rejected: true,
        };
        let found = log
            .write(|batch| {
                batch.set_log_file(id, "tracking.log", &file)?;
                batch.log_file(id)
            })
            .expect("written");
        assert_eq!(found, Some(file));
    }

    #[test]
    fn refuses_a_newer_schema() {
        let mut log = Log::in_memory().expect("a database");
        log.connection
            .execute(
                "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
                params![(VERSION + 1).to_string()],
            )
            .expect("updated");
        assert!(matches!(log.migrate(), Err(Error::NewerSchema { .. })));
    }

    #[test]
    fn a_source_is_recorded_once() {
        let mut log = Log::in_memory().expect("a database");
        let at = Timestamp::new(1_800_000_000, 0).expect("in range");
        let address = Address::Ip([192, 0, 2, 1].into());
        let (first, second) = log
            .write(|batch| {
                let first = batch.source(at, address, ReferenceId(1), SourceMode::Client, None)?;
                let second = batch.source(
                    at,
                    address,
                    ReferenceId(1),
                    SourceMode::Client,
                    Some("ntp.example"),
                )?;
                Ok((first, second))
            })
            .expect("written");
        assert_eq!(first, second);
        let name: String = log
            .connection
            .query_row("SELECT name FROM source", [], |row| row.get(0))
            .expect("a name");
        assert_eq!(name, "ntp.example");
    }

    #[test]
    fn events_are_written() {
        let mut log = Log::in_memory().expect("a database");
        let at = Timestamp::new(1_800_000_000, 0).expect("in range");
        log.write(|batch| batch.event(at, EventKind::Step, None, Some("1.5 s")))
            .expect("written");
        let kind: String = log
            .connection
            .query_row("SELECT kind FROM event", [], |row| row.get(0))
            .expect("an event");
        assert_eq!(EventKind::from_name(&kind), Some(EventKind::Step));
    }
}
