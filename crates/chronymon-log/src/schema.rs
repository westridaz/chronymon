//! The tables, as the daemon creates them and the readers expect them.
//!
//! Times are integer nanoseconds since the Unix epoch, UTC.  Every
//! table but `source`, the reports and `status` is a time series keyed
//! by `at`, the moment the daemon read the row, and holds a row only
//! when what it read had changed: chronyd is polled every second, its
//! sources far less often.

use std::fmt;

use chronymon::event::EventKind;
use chronymon_control::report::ReferenceId;

/// Bumped when the tables change shape, or what a column holds.  The
/// daemon refuses a database of a later version rather than write into
/// what it does not understand.
pub const VERSION: i64 = 18;

/// The first schema with chronyd's log files' tables.  A database of
/// schema 1 gains them, empty, on open: no migration but `TABLES`.
pub const LOG_TABLES: i64 = 2;

/// The first schema with `source_report`.  An older database gains it,
/// empty, on open, likewise; its sources' latest reports are their
/// latest samples' until the daemon next polls.
pub const SOURCE_REPORT: i64 = 3;

/// The first schema keying a log's lines by the whole line, and its
/// files by device, inode and the bytes before where reading stopped.
/// An older database's log tables are rebuilt on open, their rows
/// kept, and every log file read again from its start: the lines the
/// older keys had taken for one another are found again, and those
/// already in are not written twice.
pub const WHOLE_LINES: i64 = 4;

/// Schema 3's log tables renamed out of [`TABLES`]' way, the indexes
/// that went with them dropped, and the checkpoints, by inode alone,
/// dropped.
pub(crate) const LOG_TABLES_ASIDE: &str = "
    DROP INDEX log_measurement_source;
    DROP INDEX log_statistics_source;
    ALTER TABLE log_tracking RENAME TO old_log_tracking;
    ALTER TABLE log_measurement RENAME TO old_log_measurement;
    ALTER TABLE log_statistics RENAME TO old_log_statistics;
    ALTER TABLE refclock_sample RENAME TO old_refclock_sample;
    ALTER TABLE tempcomp_sample RENAME TO old_tempcomp_sample;
    DROP TABLE log_file;
";

/// Their rows copied into [`TABLES`]' new ones, the old dropped.  The
/// columns are as they were.
pub(crate) const LOG_TABLES_BACK: &str = "
    INSERT INTO log_tracking SELECT * FROM old_log_tracking;
    INSERT INTO log_measurement SELECT * FROM old_log_measurement;
    INSERT INTO log_statistics SELECT * FROM old_log_statistics;
    INSERT INTO refclock_sample SELECT * FROM old_refclock_sample;
    INSERT INTO tempcomp_sample SELECT * FROM old_tempcomp_sample;
    DROP TABLE old_log_tracking;
    DROP TABLE old_log_measurement;
    DROP TABLE old_log_statistics;
    DROP TABLE old_refclock_sample;
    DROP TABLE old_tempcomp_sample;
";

/// The first schema with `tracking_report`, `tracking` without its
/// unique reference time, and indexes on what the reader asks.  An
/// older database's `tracking` is rebuilt on open, its rows kept in
/// order.
pub const TRACKING_REPORT: i64 = 5;

/// An older schema's `tracking` renamed out of [`TABLES`]' way, and its
/// index dropped.
pub(crate) const TRACKING_ASIDE: &str = "
    DROP INDEX IF EXISTS tracking_at;
    ALTER TABLE tracking RENAME TO old_tracking;
";

/// Its rows copied into [`TABLES`]' new one in the order written, the
/// old dropped, and `source_sample`'s indexes by `at`, which nothing
/// reads it by, dropped.  The columns are as they were.
pub(crate) const TRACKING_BACK: &str = "
    INSERT INTO tracking SELECT * FROM old_tracking ORDER BY rowid;
    DROP TABLE old_tracking;
    DROP INDEX IF EXISTS source_sample_source;
    DROP INDEX IF EXISTS source_sample_at;
";

/// The `meta` key of chronyd's refclocks locked to others, as the
/// daemon last read chronyd's configuration: a line per lock, its
/// [`RefclockLock::stored`] text.  None before a daemon read it; empty
/// when none is locked.
pub(crate) const REFCLOCK_LOCKS: &str = "refclock_locks";

/// The `meta` key of why the daemon's last read of chronyd's
/// configuration failed; empty, or none, when it did not.
pub(crate) const CHRONY_CONFIG_ERROR: &str = "chrony_config_error";

/// The `meta` key of chronyd's `tempcomp` sensor and its interval, as
/// the daemon last read chronyd's configuration: its [`Tempcomp::stored`]
/// text.  Empty, or none, when there is no `tempcomp`.
pub(crate) const TEMPCOMP: &str = "tempcomp";

/// The `meta` key of when chronyd's `tempcomp` sensor last changed, a
/// stored timestamp: readings before it are another sensor's.  None
/// before a change was seen.
pub(crate) const TEMPCOMP_SINCE: &str = "tempcomp_since";

/// The `meta` key of how often the daemon's latest run commits what it
/// polls, in seconds: a whole number of its polls, one when it commits
/// every poll.  None before a daemon that batches its commits ran.
pub(crate) const COMMIT_INTERVAL: &str = "commit_interval";

/// A `tempcomp` directive's sensor, the file chronyd reads the
/// temperature from, and how often, in seconds, as written: what a
/// line with new coefficients keeps; and the rest of it, the
/// coefficients or a points file (`chrony.conf`, 4.3 to 4.9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tempcomp {
    pub sensor: String,
    pub interval: String,
    pub rest: String,
}

impl Tempcomp {
    /// As `meta` stores it: the sensor, the interval and the rest, a
    /// tab between each.
    pub(crate) fn stored(&self) -> String {
        format!("{}\t{}\t{}", self.sensor, self.interval, self.rest)
    }

    /// One from its [`stored`](Self::stored) text, the rest empty from a
    /// database that stored none.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut parts = text.splitn(3, '\t');
        Some(Self {
            sensor: parts.next().filter(|s| !s.is_empty())?.to_owned(),
            interval: parts.next()?.to_owned(),
            rest: parts.next().unwrap_or_default().to_owned(),
        })
    }
}

/// The directive's words after its name, as chrony.conf has them.
impl fmt::Display for Tempcomp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} {}", self.sensor, self.interval, self.rest)
    }
}

/// The `meta` key of what the daemon's watchers find wrong now: a line
/// per [`Trouble`], its [`Trouble::stored`] text.  Empty, or none, when
/// nothing is.
pub(crate) const TROUBLES: &str = "troubles";

/// Something a watcher finds wrong now, a span the journal has opened
/// and not yet closed: the event opening it, and what it is of, a PPS
/// device, a receiver, or gpsd.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trouble {
    pub kind: EventKind,
    pub owner: String,
}

impl Trouble {
    /// As `meta` stores it: the event's name and the owner, a tab
    /// between.
    pub(crate) fn stored(&self) -> String {
        format!("{}\t{}", self.kind.name(), self.owner)
    }

    /// One from its [`stored`](Self::stored) text.
    pub(crate) fn parse(line: &str) -> Option<Self> {
        let (kind, owner) = line.split_once('\t')?;
        Some(Self {
            kind: EventKind::from_name(kind)?,
            owner: owner.to_owned(),
        })
    }
}

/// A refclock locked to another, `refclock ... lock REFID` in chronyd's
/// configuration: its PPS samples are paired with the other's
/// (`chrony.conf` documentation, 4.3 to 4.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefclockLock {
    /// The refclock with the `lock` option.
    pub refclock: ReferenceId,
    /// The refclock it names.
    pub locked_to: ReferenceId,
}

impl RefclockLock {
    /// As `meta` stores it: the two reference IDs in hex, as
    /// `source.address` holds them, a space between.  `50505300
    /// 4E4D4541` is PPS locked to NMEA.
    pub(crate) fn stored(self) -> String {
        format!("{} {}", self.refclock, self.locked_to)
    }

    /// One from its [`stored`](Self::stored) text.
    pub(crate) fn parse(line: &str) -> Option<Self> {
        let (refclock, locked_to) = line.split_once(' ')?;
        let hex = |s: &str| u32::from_str_radix(s, 16).ok().map(ReferenceId);
        Some(Self {
            refclock: hex(refclock)?,
            locked_to: hex(locked_to)?,
        })
    }
}

/// `PPS locked to NMEA`.
impl fmt::Display for RefclockLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = |id: ReferenceId| id.text().unwrap_or_else(|| id.to_string());
        write!(
            f,
            "{} locked to {}",
            name(self.refclock),
            name(self.locked_to)
        )
    }
}

/// The first schema keying a log file by its inode alone, not its
/// device too, whose number can change across boots (LVM, btrfs): the
/// bytes before where reading stopped already tell a reused inode.  An
/// older database's `log_file` is rebuilt on open, of each inode the
/// row last written.
pub const INODE_KEY: i64 = 6;

/// The first schema with `gnss`, what gpsd says of each receiver.  An
/// older database gains it, empty, on open: no migration but `TABLES`.
pub const GNSS: i64 = 7;

/// The first schema with `poll_interval`, how often each run of the
/// daemon polled.  An older database gains it, empty, on open: no
/// migration but `TABLES`; its runs' intervals are not known.
pub const POLL_INTERVAL: i64 = 8;

/// The first schema whose tempcomp readings start when the daemon first
/// recorded a `tempcomp` line (`meta` `tempcomp_since`), not only when
/// the sensor changed: those before, read from tempcomp.log, may be
/// another sensor's.  An older database with a line recorded and no
/// start gets one: its first daemon start, when it first read
/// chronyd's configuration.
pub const TEMPCOMP_FROM_FIRST: i64 = 9;

/// The first schema with `refclock_sample_pulse`, each refclock's
/// pulses and not, by time: whether a PPS steered a clock update is a
/// few lookups in it, not a read of every sample.  An older database
/// gains it on open: no migration but `TABLES`.
pub const PULSE_INDEX: i64 = 10;

/// The first schema with `server_stats`, chronyd's counters as a
/// server.  An older database gains it, empty, on open: no migration
/// but `TABLES`.
pub const SERVER_STATS: i64 = 11;

/// The first schema with `host_health`, `client_counts`, `client_top`,
/// `pool_score` and `gnss_constellation`.  An older database gains them, empty, on open: no
/// migration but `TABLES`.
pub const HEALTH: i64 = 12;

/// The first schema with `client_counts`' and `client_top`'s `local`,
/// LAN clients told from the internet's, `gnss_satellite` and
/// `pool_monitor`.  Schema 12's two client tables gain their columns by
/// [`CLIENTS_LOCAL`]; older ones are made with them.
pub const SKY: i64 = 13;

/// The first schema with `appliance`.  An older database gains it,
/// empty, on open: no migration but `TABLES`.
pub const APPLIANCES: i64 = 15;

/// The first schema with `appliance`'s timing, PTP, power and client
/// columns: an appliance watched alone has its own dashboard.  Schema
/// 15's gains them by [`APPLIANCE_TIMING_COLUMNS`].
pub const APPLIANCE_TIMING: i64 = 16;

/// The first schema with `appliance_source`, a watched appliance's NTP
/// sources.  An older database gains it, empty, on open: no migration
/// but `TABLES`.
pub const APPLIANCE_SOURCES: i64 = 17;

/// The first schema whose `pool_score` and `pool_monitor` are by
/// address: a server known to the NTP Pool by several, as an appliance
/// by its IPv4 and its IPv6 address, has a score and monitors for each.
/// Older ones' rows are kept, as the address `pool_address` names.
pub const POOL_BY_ADDRESS: i64 = 18;

/// The first schema with `pool_score`, by [`HEALTH`]; older ones have
/// no pool tables to carry over.
const POOL_TABLES: i64 = 12;

/// An older schema's pool tables renamed out of [`TABLES`]' way, when
/// it has them.
pub(crate) fn pool_aside(found: i64) -> String {
    let monitors = if found >= SKY {
        "ALTER TABLE pool_monitor RENAME TO old_pool_monitor;"
    } else {
        ""
    };
    format!("ALTER TABLE pool_score RENAME TO old_pool_score; {monitors}")
}

/// Their rows copied into [`TABLES`]' new ones, as of the address
/// `pool_address` named, or none if it named none; the old dropped.
pub(crate) fn pool_back(found: i64) -> String {
    let address = format!("COALESCE((SELECT value FROM meta WHERE key = '{POOL_ADDRESS}'), '')");
    let monitors = if found >= SKY {
        format!(
            "INSERT INTO pool_monitor (address, id, name, type, status, score, avg_rtt, at, offset,
                 rtt)
                 SELECT {address}, id, name, type, status, score, avg_rtt, at, offset, rtt
                 FROM old_pool_monitor;
             DROP TABLE old_pool_monitor;"
        )
    } else {
        String::new()
    };
    format!(
        "INSERT INTO pool_score (address, at, score, step, offset)
             SELECT {address}, at, score, step, offset FROM old_pool_score;
         DROP TABLE old_pool_score;
         {monitors}"
    )
}

/// Whether an older schema's pool tables are carried over.
pub(crate) const fn pool_carried(found: i64) -> bool {
    found >= POOL_TABLES && found < POOL_BY_ADDRESS
}

/// Schema 15's `appliance`'s new columns: NULL in a row from before.
pub(crate) const APPLIANCE_TIMING_COLUMNS: &str = "
    ALTER TABLE appliance ADD COLUMN board_temperature REAL;
    ALTER TABLE appliance ADD COLUMN oscillator_temperature REAL;
    ALTER TABLE appliance ADD COLUMN discipline REAL;
    ALTER TABLE appliance ADD COLUMN pps_gps_stddev REAL;
    ALTER TABLE appliance ADD COLUMN pps_in_offset REAL;
    ALTER TABLE appliance ADD COLUMN pps_out_offset REAL;
    ALTER TABLE appliance ADD COLUMN pps_hold_offset REAL;
    ALTER TABLE appliance ADD COLUMN pps_gps_frequency REAL;
    ALTER TABLE appliance ADD COLUMN pps_out_frequency REAL;
    ALTER TABLE appliance ADD COLUMN ptp_state TEXT;
    ALTER TABLE appliance ADD COLUMN power_status TEXT;
    ALTER TABLE appliance ADD COLUMN clients_v4 INTEGER;
    ALTER TABLE appliance ADD COLUMN clients_v6 INTEGER;
";

/// The `meta` key of the appliance this database watches alone, its
/// name, when chronymond watches one in place of chronyd: chronymon-web
/// then serves that appliance's dashboard.
pub const WATCHED_APPLIANCE: &str = "watched_appliance";

/// The `meta` key of the names a watched appliance's sources are shown
/// by, `ADDRESS=NAME` comma-separated, as chronymond was last told:
/// the LAN's own servers, which its peer table gives by address.
pub const SOURCE_NAMES: &str = "source_names";

/// The first schema with `client_country`.  An older database gains it,
/// empty, on open: no migration but `TABLES`.
pub const COUNTRIES: i64 = 14;

/// Schema 12's client tables' new columns: NULL in a row from before,
/// when LAN and internet were counted together.
pub(crate) const CLIENTS_LOCAL: &str = "
    ALTER TABLE client_counts ADD COLUMN local INTEGER;
    ALTER TABLE client_counts ADD COLUMN local_active INTEGER;
    ALTER TABLE client_top ADD COLUMN local INTEGER NOT NULL DEFAULT 0;
";

/// The tables [`crate::writer::Batch::prune`] deletes old rows from:
/// measurements, a row every poll or every few, by `at`.  Not the
/// journal, the pool's scores, the reports or `meta`: few rows, and
/// what tells what happened.
pub(crate) const PRUNED: [&str; 18] = [
    "tracking",
    "source_sample",
    "source_stats",
    "ntp_sample",
    "selection",
    "log_tracking",
    "log_measurement",
    "log_statistics",
    "refclock_sample",
    "tempcomp_sample",
    "gnss",
    "gnss_constellation",
    "gnss_satellite",
    "server_stats",
    "host_health",
    "client_counts",
    "appliance",
    "appliance_source",
];

/// The `meta` key of the IP-to-country database clients were last
/// placed by: its kind and build date, as the daemon describes it.
pub(crate) const GEOIP_DATABASE: &str = "geoip_database";

/// The `meta` key of where gpsd's receiver is, in whole degrees,
/// `device latitude longitude`; none before a fix.
pub(crate) const RECEIVER_PLACE: &str = "receiver_place";

/// The `meta` key of the days of rows kept, as chronymond was last told;
/// none or 0 keeps all.
pub(crate) const RETENTION_DAYS: &str = "retention_days";

/// The `meta` key of the address the NTP Pool knows this server by,
/// before schema 18; none when not asked for.
pub(crate) const POOL_ADDRESS: &str = "pool_address";

/// The `meta` key of the addresses the NTP Pool knows this server by,
/// comma-separated, as chronymond was last told; none when not asked
/// for.
pub(crate) const POOL_ADDRESSES: &str = "pool_addresses";

/// A `tempcomp_since` for an older database with a `tempcomp` line
/// recorded and none: its first daemon start.
pub(crate) fn tempcomp_since_first() -> String {
    format!(
        "INSERT INTO meta (key, value)
             SELECT '{TEMPCOMP_SINCE}', CAST(MIN(at) AS TEXT) FROM event WHERE kind = '{start}'
             HAVING MIN(at) IS NOT NULL
                AND EXISTS (SELECT 1 FROM meta WHERE key = '{TEMPCOMP}' AND value != '')
                AND NOT EXISTS (SELECT 1 FROM meta WHERE key = '{TEMPCOMP_SINCE}');",
        start = EventKind::DaemonStart.name(),
    )
}

/// An older schema's `log_file` renamed out of [`TABLES`]' way.
pub(crate) const LOG_FILE_ASIDE: &str = "
    ALTER TABLE log_file RENAME TO old_log_file;
";

/// Of each inode, its row last written copied into [`TABLES`]' new
/// `log_file`, the old dropped.  Another device's of the same inode is
/// most likely the same file before a boot renumbered it; if not, its
/// fingerprint differs and it is read again from its start.
pub(crate) const LOG_FILE_BACK: &str = "
    INSERT INTO log_file (inode, path, length, read, fingerprint, rejected)
        SELECT inode, path, length, read, fingerprint, rejected FROM old_log_file
        WHERE rowid IN (SELECT MAX(rowid) FROM old_log_file GROUP BY inode);
    DROP TABLE old_log_file;
";

/// Facts about the database itself, the schema version first.
pub(crate) const META: &str = "CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;";

/// Every other table, as of [`VERSION`].  Each `IF NOT EXISTS`, so a
/// later version's migration adds what an older database lacks.
pub(crate) const TABLES: &str = r"
    -- The daemon's view of chronyd as of its last poll, one row: what
    -- the web view's status strip shows, and how it tells a stale feed
    -- from a quiet one.
    -- How often the daemon polled, a row each time it started: a clock
    -- update a poll first sees was made after the poll before it, so
    -- the compensation in it can be told within about that.
    CREATE TABLE IF NOT EXISTS poll_interval (
        at      INTEGER NOT NULL,
        seconds REAL    NOT NULL
    ) STRICT;

    CREATE TABLE IF NOT EXISTS status (
        id          INTEGER PRIMARY KEY CHECK (id = 1),
        polled_at   INTEGER NOT NULL,
        -- 'up', 'down' or 'unsupported'.
        state       TEXT    NOT NULL,
        detail      TEXT,
        chronyd_pid INTEGER
    ) STRICT;

    -- Every source chronyd has reported, by address: an IP address, or
    -- a refclock's reference ID as eight hex digits.
    CREATE TABLE IF NOT EXISTS source (
        id           INTEGER PRIMARY KEY,
        address      TEXT    NOT NULL UNIQUE,
        reference_id INTEGER NOT NULL,
        -- 'client', 'peer' or 'refclock'.
        mode         TEXT    NOT NULL,
        -- As configured (`sourcename`), or a refclock's reference ID
        -- as text.
        name         TEXT,
        first_seen   INTEGER NOT NULL,
        last_seen    INTEGER NOT NULL
    ) STRICT;

    -- `sources`, as chronyd last reported each source: what the
    -- Sources table shows.  Replaced when anything but the sample's age
    -- changes, and kept when a source is removed.  `source_sample`
    -- keeps the history, of samples only: a source's reach falling to
    -- 0, or its samples dropped by a restart, are here alone.
    CREATE TABLE IF NOT EXISTS source_report (
        source_id                   INTEGER PRIMARY KEY REFERENCES source(id),
        at                          INTEGER NOT NULL,
        poll                        INTEGER NOT NULL,
        stratum                     INTEGER NOT NULL,
        -- As `source_sample`'s.
        state                       TEXT    NOT NULL,
        reachability                INTEGER NOT NULL,
        -- When the last sample arrived, as `source_sample`'s; NULL, as
        -- are the three after it, while chronyd has no sample.
        sample_time                 INTEGER,
        latest_measurement          REAL,
        original_latest_measurement REAL,
        latest_measurement_error    REAL
    ) STRICT;

    -- `tracking`, as chronyd last reported it: what the status strip
    -- shows.  Replaced when anything changes.  `tracking` keeps the
    -- history, which cannot say which report is chronyd's latest: its
    -- reference time is 0 while unsynchronized, and goes back with a
    -- backward step.
    CREATE TABLE IF NOT EXISTS tracking_report (
        id                   INTEGER PRIMARY KEY CHECK (id = 1),
        at                   INTEGER NOT NULL,
        -- As `tracking`'s.
        reference_time       INTEGER NOT NULL,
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

    -- `tracking`, one row per clock update: its last offset or their
    -- RMS changing, not its reference time alone, which chronyd moves
    -- on every slew (`handle_slew`, chrony 4.8 `reference.c:175`); and
    -- the daemon's first read, unless of the last row's reference time
    -- or update (last offset, RMS and reference), already recorded.  An older database's rows are per
    -- change of the reference time, losing sync included.
    CREATE TABLE IF NOT EXISTS tracking (
        at                   INTEGER NOT NULL,
        -- 0 while chronyd is unsynchronized (`REF_GetReferenceParams`,
        -- chrony 4.8 `reference.c:1216`).
        reference_time       INTEGER NOT NULL,
        reference_id         INTEGER NOT NULL,
        reference_address    TEXT    NOT NULL,
        stratum              INTEGER NOT NULL,
        -- 'normal', 'insert', 'delete' or 'unsynchronized'.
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
    CREATE INDEX IF NOT EXISTS tracking_at ON tracking(at);
    CREATE INDEX IF NOT EXISTS tracking_reference_time ON tracking(reference_time);

    -- `sources`, one row per new sample from a source.
    CREATE TABLE IF NOT EXISTS source_sample (
        at                          INTEGER NOT NULL,
        source_id                   INTEGER NOT NULL REFERENCES source(id),
        -- When the sample arrived: `at` less its age, to the second.
        sample_time                 INTEGER NOT NULL,
        poll                        INTEGER NOT NULL,
        stratum                     INTEGER NOT NULL,
        -- 'selected', 'nonselectable', 'falseticker', 'jittery',
        -- 'combined' or 'not_combined'.
        state                       TEXT    NOT NULL,
        reachability                INTEGER NOT NULL,
        latest_measurement          REAL    NOT NULL,
        original_latest_measurement REAL    NOT NULL,
        latest_measurement_error    REAL    NOT NULL
    ) STRICT;
    -- By `sample_time`, which the reader places them by, not `at`.
    CREATE INDEX IF NOT EXISTS source_sample_source_time
        ON source_sample(source_id, sample_time);
    CREATE INDEX IF NOT EXISTS source_sample_time ON source_sample(sample_time);

    -- `sourcestats`, one row per change of chronyd's regression: not
    -- of the estimated offset and its error alone, which chronyd
    -- extrapolates to the time of the report (`SST_DoSourcestatsReport`,
    -- chrony 4.8 `sourcestats.c:1019`), so they change every poll.
    -- Those two are as of the poll that found the change.
    CREATE TABLE IF NOT EXISTS source_stats (
        at                     INTEGER NOT NULL,
        source_id              INTEGER NOT NULL REFERENCES source(id),
        samples                INTEGER NOT NULL,
        runs                   INTEGER NOT NULL,
        span                   INTEGER NOT NULL,
        standard_deviation     REAL    NOT NULL,
        residual_frequency     REAL    NOT NULL,
        skew                   REAL    NOT NULL,
        estimated_offset       REAL    NOT NULL,
        estimated_offset_error REAL    NOT NULL
    ) STRICT;
    CREATE INDEX IF NOT EXISTS source_stats_source ON source_stats(source_id, at);
    CREATE INDEX IF NOT EXISTS source_stats_at ON source_stats(at);

    -- `ntpdata`, one row per valid packet from an NTP source.
    CREATE TABLE IF NOT EXISTS ntp_sample (
        at                INTEGER NOT NULL,
        source_id         INTEGER NOT NULL REFERENCES source(id),
        offset            REAL    NOT NULL,
        peer_delay        REAL    NOT NULL,
        peer_dispersion   REAL    NOT NULL,
        response_time     REAL    NOT NULL,
        jitter_asymmetry  REAL    NOT NULL,
        root_delay        REAL    NOT NULL,
        root_dispersion   REAL    NOT NULL,
        stratum           INTEGER NOT NULL,
        poll              INTEGER NOT NULL,
        precision         INTEGER NOT NULL,
        leap              INTEGER NOT NULL,
        reference_id      INTEGER NOT NULL,
        reference_time    INTEGER NOT NULL,
        tests             INTEGER NOT NULL,
        interleaved       INTEGER NOT NULL,
        authenticated     INTEGER NOT NULL,
        total_transmitted INTEGER NOT NULL,
        total_received    INTEGER NOT NULL,
        total_valid       INTEGER NOT NULL,
        total_good        INTEGER NOT NULL
    ) STRICT;
    CREATE INDEX IF NOT EXISTS ntp_sample_source ON ntp_sample(source_id, at);
    CREATE INDEX IF NOT EXISTS ntp_sample_at ON ntp_sample(at);

    -- `selectdata`, one row per change in how selection treats a source.
    CREATE TABLE IF NOT EXISTS selection (
        at                 INTEGER NOT NULL,
        source_id          INTEGER NOT NULL REFERENCES source(id),
        -- chronyd's state character: '*', '+', 'x', 'N', ...
        state              TEXT    NOT NULL,
        authenticated      INTEGER NOT NULL,
        leap               TEXT    NOT NULL,
        -- RPY_SD_OPTION_* bits.
        configured_options INTEGER NOT NULL,
        effective_options  INTEGER NOT NULL,
        score              REAL    NOT NULL,
        low_limit          REAL    NOT NULL,
        high_limit         REAL    NOT NULL
    ) STRICT;
    CREATE INDEX IF NOT EXISTS selection_source ON selection(source_id, at);
    CREATE INDEX IF NOT EXISTS selection_at ON selection(at);

    -- What happened: restarts, steps, source changes (`EventKind`).
    CREATE TABLE IF NOT EXISTS event (
        at        INTEGER NOT NULL,
        kind      TEXT    NOT NULL,
        source_id INTEGER REFERENCES source(id),
        detail    TEXT
    ) STRICT;
    CREATE INDEX IF NOT EXISTS event_at ON event(at);
    CREATE INDEX IF NOT EXISTS event_source ON event(source_id, at);

    -- chronyd's own log files, read alongside the control protocol: the
    -- full record of every sample (the protocol gives the last), the
    -- only one of refclock and tempcomp samples, and the history from
    -- before the daemon ran.  Times are to the second but for
    -- refclocks, so each is keyed by the whole line: two packets from
    -- one source in a second are two rows, and a line read twice is
    -- one.

    -- tracking.log.
    CREATE TABLE IF NOT EXISTS log_tracking (
        at                   INTEGER NOT NULL,
        reference            TEXT    NOT NULL,
        stratum              INTEGER NOT NULL,
        frequency            REAL    NOT NULL,
        skew                 REAL    NOT NULL,
        offset               REAL    NOT NULL,
        -- 'N', '+', '-' or '?'.
        leap                 TEXT    NOT NULL,
        combined_sources     INTEGER NOT NULL,
        offset_sd            REAL    NOT NULL,
        remaining_correction REAL    NOT NULL,
        root_delay           REAL    NOT NULL,
        root_dispersion      REAL    NOT NULL,
        max_error            REAL    NOT NULL
    ) STRICT;
    CREATE UNIQUE INDEX IF NOT EXISTS log_tracking_line ON log_tracking (at, reference,
        stratum, frequency, skew, offset, leap, combined_sources, offset_sd,
        remaining_correction, root_delay, root_dispersion, max_error);

    -- measurements.log.
    CREATE TABLE IF NOT EXISTS log_measurement (
        at                        INTEGER NOT NULL,
        source                    TEXT    NOT NULL,
        leap                      TEXT    NOT NULL,
        stratum                   INTEGER NOT NULL,
        tests                     INTEGER NOT NULL,
        local_poll                INTEGER NOT NULL,
        remote_poll               INTEGER NOT NULL,
        score                     REAL    NOT NULL,
        offset                    REAL    NOT NULL,
        peer_delay                REAL    NOT NULL,
        peer_dispersion           REAL    NOT NULL,
        root_delay                REAL    NOT NULL,
        root_dispersion           REAL    NOT NULL,
        reference_id              INTEGER NOT NULL,
        mode                      INTEGER NOT NULL,
        interleaved               INTEGER NOT NULL,
        transmit_timestamp_source TEXT    NOT NULL,
        receive_timestamp_source  TEXT    NOT NULL
    ) STRICT;
    CREATE UNIQUE INDEX IF NOT EXISTS log_measurement_line ON log_measurement (at, source,
        leap, stratum, tests, local_poll, remote_poll, score, offset, peer_delay,
        peer_dispersion, root_delay, root_dispersion, reference_id, mode, interleaved,
        transmit_timestamp_source, receive_timestamp_source);
    CREATE INDEX IF NOT EXISTS log_measurement_source ON log_measurement(source, at);

    -- statistics.log.  Frequencies as fractions, as the log has them.
    CREATE TABLE IF NOT EXISTS log_statistics (
        at                 INTEGER NOT NULL,
        source             TEXT    NOT NULL,
        standard_deviation REAL    NOT NULL,
        estimated_offset   REAL    NOT NULL,
        offset_sd          REAL    NOT NULL,
        residual_frequency REAL    NOT NULL,
        skew               REAL    NOT NULL,
        stress             REAL    NOT NULL,
        samples            INTEGER NOT NULL,
        best_start         INTEGER NOT NULL,
        runs               INTEGER NOT NULL,
        asymmetry          REAL    NOT NULL
    ) STRICT;
    CREATE UNIQUE INDEX IF NOT EXISTS log_statistics_line ON log_statistics (at, source,
        standard_deviation, estimated_offset, offset_sd, residual_frequency, skew, stress,
        samples, best_start, runs, asymmetry);
    CREATE INDEX IF NOT EXISTS log_statistics_source ON log_statistics(source, at);

    -- refclocks.log.  The driver's fields are NULL in a filtered sample,
    -- `-` in the log (`log_sample`, refclock.c, 4.3 to 4.9).
    CREATE TABLE IF NOT EXISTS refclock_sample (
        at            INTEGER NOT NULL,
        reference     TEXT    NOT NULL,
        driver_polls  INTEGER,
        leap          TEXT    NOT NULL,
        pulse         INTEGER,
        raw_offset    REAL,
        cooked_offset REAL    NOT NULL,
        dispersion    REAL    NOT NULL
    ) STRICT;
    -- NULLs are distinct in a key, so each is keyed as the log writes
    -- it, `-`: text, never equal to a number.  A filtered sample read
    -- twice is one row; a raw one with the same values beside it is
    -- another.
    CREATE UNIQUE INDEX IF NOT EXISTS refclock_sample_line ON refclock_sample (at, reference,
        IFNULL(driver_polls, '-'), leap, IFNULL(pulse, '-'), IFNULL(raw_offset, '-'),
        cooked_offset, dispersion);
    CREATE INDEX IF NOT EXISTS refclock_sample_reference ON refclock_sample(reference, at);
    CREATE INDEX IF NOT EXISTS refclock_sample_pulse ON refclock_sample(reference, pulse, at);

    -- tempcomp.log.
    CREATE TABLE IF NOT EXISTS tempcomp_sample (
        at           INTEGER NOT NULL,
        temperature  REAL    NOT NULL,
        compensation REAL    NOT NULL
    ) STRICT;
    CREATE UNIQUE INDEX IF NOT EXISTS tempcomp_sample_line ON tempcomp_sample (at,
        temperature, compensation);

    -- What gpsd says of each receiver, by its device: a row when its
    -- fix's mode or status changes, and for its satellites and
    -- dilutions of precision, to 0.1, at most a minute apart
    -- (gpsd_json(5), 3.25).  `mode` is TPV's: 0 unknown, 1 no fix, 2 2D, 3 3D;
    -- `status` TPV's, absent when gpsd gives none: 7 a surveyed-in
    -- position, a timing receiver's.  The rest from the last SKY that
    -- listed its satellites; gpsd also sends SKYs of dilutions alone,
    -- which can disagree with them.
    CREATE TABLE IF NOT EXISTS gnss (
        at              INTEGER NOT NULL,
        device          TEXT    NOT NULL,
        mode            INTEGER NOT NULL,
        status          INTEGER,
        satellites_used INTEGER,
        satellites_seen INTEGER,
        gdop            REAL,
        pdop            REAL,
        hdop            REAL,
        vdop            REAL,
        tdop            REAL
    ) STRICT;
    CREATE INDEX IF NOT EXISTS gnss_device ON gnss(device, at);
    CREATE INDEX IF NOT EXISTS gnss_at ON gnss(at);

    -- `serverstats`, chronyd's counters as a server since it started: a
    -- row when its NTP counters changed and a minute has passed since
    -- the last, and at once when they went back or chronyd restarted,
    -- so a reset is never taken for traffic.  What was served between
    -- two rows is their difference.  Control requests, the daemon's
    -- own polls among them, change every poll and make no row alone.
    CREATE TABLE IF NOT EXISTS server_stats (
        at                INTEGER NOT NULL,
        ntp_received      INTEGER NOT NULL,
        ntp_dropped       INTEGER NOT NULL,
        command_received  INTEGER NOT NULL,
        command_dropped   INTEGER NOT NULL,
        log_dropped       INTEGER NOT NULL,
        nts_ke_accepted   INTEGER NOT NULL,
        nts_ke_dropped    INTEGER NOT NULL,
        ntp_authenticated INTEGER NOT NULL,
        ntp_interleaved   INTEGER NOT NULL,
        -- Responses sent: a transmit timestamp is counted for each as it
        -- is made, wherever taken (`CLG_UpdateNtpStats`, clientlog.c).
        -- NULL before chrony 4.4, which does not count them.
        responses_sent    INTEGER
    ) STRICT;
    CREATE INDEX IF NOT EXISTS server_stats_at ON server_stats(at);

    -- The host chronyd runs on, a row a minute: its CPU's temperature,
    -- in degrees Celsius, NULL without a thermal zone; the load
    -- averages; memory, bytes, NULL when /proc/meminfo is not read;
    -- and bytes received and sent on every interface but loopback since
    -- boot, whose differences are the traffic.
    CREATE TABLE IF NOT EXISTS host_health (
        at               INTEGER NOT NULL,
        cpu_temperature  REAL,
        load1            REAL    NOT NULL,
        load5            REAL    NOT NULL,
        load15           REAL    NOT NULL,
        memory_total     INTEGER,
        memory_available INTEGER,
        rx_bytes         INTEGER NOT NULL,
        tx_bytes         INTEGER NOT NULL
    ) STRICT;
    CREATE INDEX IF NOT EXISTS host_health_at ON host_health(at);

    -- chronyd's client log (`clients`), counted every few minutes: its
    -- NTP clients, of them those over IPv4 and IPv6, and those whose
    -- last request was within `window` seconds; and of each, those on
    -- the LAN (a private, link-local, unique-local or shared address),
    -- NULL before schema 13.  The log holds as many clients as
    -- `clientloglimit` allows, the oldest dropped.
    CREATE TABLE IF NOT EXISTS client_counts (
        at           INTEGER NOT NULL,
        clients      INTEGER NOT NULL,
        ipv4         INTEGER NOT NULL,
        ipv6         INTEGER NOT NULL,
        active       INTEGER NOT NULL,
        window       INTEGER NOT NULL,
        local        INTEGER,
        local_active INTEGER
    ) STRICT;
    CREATE INDEX IF NOT EXISTS client_counts_at ON client_counts(at);

    -- The busiest NTP clients as last counted, by requests, replaced at
    -- each count: as many on the LAN (`local` 1) as from the internet.
    -- `interval`, log2 seconds between requests, NULL when chronyd
    -- cannot say; `last_ago`, seconds before `at`.
    CREATE TABLE IF NOT EXISTS client_top (
        rank      INTEGER PRIMARY KEY,
        at        INTEGER NOT NULL,
        address   TEXT    NOT NULL,
        ntp_hits  INTEGER NOT NULL,
        ntp_drops INTEGER NOT NULL,
        interval  INTEGER,
        last_ago  INTEGER,
        local     INTEGER NOT NULL DEFAULT 0
    ) STRICT;

    -- What gpsd's SKY says of each receiver's satellites, by
    -- constellation ('GPS', 'SBAS', 'Galileo', 'BeiDou', 'IMES', 'QZSS',
    -- 'GLONASS', 'NavIC', or 'other'), a row each at most a minute
    -- apart: those seen, those used, and their mean signal-to-noise
    -- ratios, dB-Hz, of those with one, NULL when none has.
    CREATE TABLE IF NOT EXISTS gnss_constellation (
        at            INTEGER NOT NULL,
        device        TEXT    NOT NULL,
        constellation TEXT    NOT NULL,
        seen          INTEGER NOT NULL,
        used          INTEGER NOT NULL,
        snr_mean      REAL,
        snr_used_mean REAL
    ) STRICT;
    CREATE INDEX IF NOT EXISTS gnss_constellation_at ON gnss_constellation(at);

    -- Each satellite gpsd's SKY lists, every few minutes: where it is
    -- (azimuth and elevation, degrees, NULL when not known), its
    -- signal-to-noise ratio, dB-Hz, NULL without one, and whether it is
    -- used.  Its track across the sky shows where the antenna's view is
    -- blocked.
    CREATE TABLE IF NOT EXISTS gnss_satellite (
        at            INTEGER NOT NULL,
        device        TEXT    NOT NULL,
        constellation TEXT    NOT NULL,
        svid          INTEGER NOT NULL,
        azimuth       REAL,
        elevation     REAL,
        snr           REAL,
        used          INTEGER NOT NULL
    ) STRICT;
    CREATE INDEX IF NOT EXISTS gnss_satellite_at ON gnss_satellite(at);

    -- Other NTP servers on the network, appliances chronymond reads the
    -- status of over HTTP (CenterClick's /json), a row a read: the name
    -- they were given; what they said of themselves (model, software,
    -- uptime in seconds); their NTP (status, stratum, leap, clock and
    -- system jitter in seconds, PLL frequency in ppm, packets received
    -- and sent a second, clients tracked); their GNSS (fix, satellites
    -- seen and used, mean signal in dB-Hz); and their health
    -- (temperature in degrees Celsius, DC power in volts, CPU used, a
    -- share, memory used and its total in MiB).  `error` says why a read
    -- failed, the rest NULL.
    CREATE TABLE IF NOT EXISTS appliance (
        at            INTEGER NOT NULL,
        name          TEXT    NOT NULL,
        error         TEXT,
        model         TEXT,
        version       TEXT,
        uptime        INTEGER,
        status        TEXT,
        stratum       INTEGER,
        leap          TEXT,
        clock_jitter  REAL,
        system_jitter REAL,
        pll_frequency REAL,
        rx_rate       REAL,
        tx_rate       REAL,
        clients       INTEGER,
        gnss_mode     TEXT,
        sats_seen     INTEGER,
        sats_used     INTEGER,
        snr_mean      REAL,
        temperature   REAL,
        power         REAL,
        cpu           REAL,
        memory_used   REAL,
        memory_total  REAL,
        -- Degrees Celsius: the board's and the oscillator's, beside the
        -- SoC's in temperature.
        board_temperature      REAL,
        oscillator_temperature REAL,
        -- The oscillator's control, percent of its range.
        discipline     REAL,
        -- Seconds: the standard deviation of the GNSS receiver's PPS
        -- against the oscillator, and the offsets of the PPS input, the
        -- PPS output and holdover's from it.
        pps_gps_stddev  REAL,
        pps_in_offset   REAL,
        pps_out_offset  REAL,
        pps_hold_offset REAL,
        -- Parts per billion: the PPS's frequency against the oscillator.
        pps_gps_frequency REAL,
        pps_out_frequency REAL,
        -- PTP's port state, MASTER, SLAVE, ...; the power's status.
        ptp_state    TEXT,
        power_status TEXT,
        -- Clients tracked by address family.
        clients_v4 INTEGER,
        clients_v6 INTEGER
    ) STRICT;
    CREATE INDEX IF NOT EXISTS appliance_at ON appliance(at);

    -- A watched appliance's NTP sources, a row a source a read, as its
    -- ntpd's peer table (`ntpq -p`) shows them: `tally` its mark (`*`
    -- the system peer, `o` the PPS peer, `+` a candidate, `-` an
    -- outlier, `x` a falseticker, `#` a backup, ` ` discarded),
    -- `remote` and `refid`, `type` (`l` local, `u` unicast, `p` pool,
    -- `b` broadcast, `m` multicast, `s` symmetric), `since` the seconds
    -- since its last packet, `poll` its interval in seconds, `reach` its
    -- register as a number, and `delay`, `offset` and `jitter` in
    -- seconds.
    CREATE TABLE IF NOT EXISTS appliance_source (
        at      INTEGER NOT NULL,
        name    TEXT    NOT NULL,
        tally   TEXT    NOT NULL,
        remote  TEXT    NOT NULL,
        refid   TEXT    NOT NULL,
        stratum INTEGER,
        type    TEXT,
        since   INTEGER,
        poll    INTEGER,
        reach   INTEGER,
        delay   REAL,
        offset  REAL,
        jitter  REAL
    ) STRICT;
    CREATE INDEX IF NOT EXISTS appliance_source_at ON appliance_source(at);

    -- chronyd's NTP clients from the internet by country, as of the
    -- last count, replaced each time: the country's ISO 3166-1 alpha-2
    -- code, by the GeoIP database chronymond was given, how many
    -- clients the log holds from it and how many asked within the
    -- count's window.  Clients no database places are not here.
    CREATE TABLE IF NOT EXISTS client_country (
        country TEXT    NOT NULL PRIMARY KEY,
        at      INTEGER NOT NULL,
        clients INTEGER NOT NULL,
        active  INTEGER NOT NULL
    ) STRICT;

    -- The NTP Pool's monitors of this server as last fetched, by the
    -- address the pool knows it by, each address's replaced each time: each one's status ('active', 'testing', 'candidate'),
    -- score, mean round trip, ms, when it last scored, and the offset,
    -- seconds, and round trip it last measured, NULL when not given.
    CREATE TABLE IF NOT EXISTS pool_monitor (
        address TEXT    NOT NULL,
        id      INTEGER NOT NULL,
        name    TEXT    NOT NULL,
        type    TEXT    NOT NULL,
        status  TEXT    NOT NULL,
        score   REAL,
        avg_rtt REAL,
        at      INTEGER,
        offset  REAL,
        rtt     REAL,
        PRIMARY KEY (address, id)
    ) STRICT;

    -- The NTP Pool's score of this server, as its scores API gives it
    -- (`/scores/IP/json`): a row per score, at the pool's time, by the
    -- address the pool knows the server by.
    CREATE TABLE IF NOT EXISTS pool_score (
        address TEXT    NOT NULL,
        at      INTEGER NOT NULL,
        score   REAL    NOT NULL,
        step    REAL    NOT NULL,
        offset  REAL,
        PRIMARY KEY (address, at)
    ) STRICT;
    CREATE INDEX IF NOT EXISTS pool_score_at ON pool_score(at);

    -- How far each log file has been read, by inode, which survives
    -- logrotate's renames: a file grown since is read from here, one of
    -- the same length is not read again.  Not by device too, whose
    -- number can change across boots (LVM, btrfs).
    CREATE TABLE IF NOT EXISTS log_file (
        inode       INTEGER PRIMARY KEY,
        path        TEXT    NOT NULL,
        length      INTEGER NOT NULL,
        read        INTEGER NOT NULL,
        -- The bytes just before `read`, a line or two: changed or gone,
        -- the file was truncated and rewritten, or the inode reused, and
        -- it is read from its start.
        fingerprint BLOB    NOT NULL,
        -- 1 when its header was refused: none of this file is read,
        -- however it grows.
        rejected    INTEGER NOT NULL
    ) STRICT;
";
