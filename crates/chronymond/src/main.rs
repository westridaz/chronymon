//! chronymond: polls chronyd's control socket and records what it
//! reports, and what happens to it and the host, in chronymon's
//! database.  See `PLAN.md`.

use std::io::ErrorKind;
use std::net::IpAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context as _;
use anyhow::Result;
use chronymon_control::client::Client;
use chronymon_control::client::DEFAULT_SOCKET;
use chronymon_control::client::Server;
use chronymon_control::error::Error as ControlError;
use chronymon_control::error::Status;
use chronymon_log::schema::Trouble;
use chronymon_log::writer::ChronydState;
use chronymon_log::writer::Log;
use clap::Parser;
use jiff::Timestamp;
use signal_hook::consts::SIGINT;
use signal_hook::consts::SIGTERM;
use signal_hook::iterator::Signals;

use crate::appliances::Appliance;
use crate::appliances::Appliances;
use crate::clients::Clients;
use crate::clock::Reading;
use crate::clock::Steps;
use crate::collect::Collector;
use crate::config::ConfigSource;
use crate::geoip::GeoIp;
use crate::gpsd::Address as GpsdAddress;
use crate::gpsd::Gpsd;
use crate::gpsd::Place as GpsdPlace;
use crate::health::Health;
use crate::ingest::Ingest;
use crate::lifecycle::Host;
use crate::pool::Pool;
use crate::pps::Device as PpsDevice;
use crate::pps::Pps;
use crate::retention::Retention;

mod appliances;
mod clients;
mod clock;
mod collect;
mod config;
mod geoip;
mod gpsd;
mod health;
mod host;
mod ingest;
mod lifecycle;
mod ntpq;
mod pool;
mod pps;
mod retention;
mod time;
mod watch;

/// Options, each also settable in the environment, which is how
/// `/etc/default/chronymond` sets them.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    /// chronyd's control socket, a path, or its UDP command port, an
    /// address: `127.0.0.1`, `[::1]:323`.  Over UDP chronyd must open
    /// the reports read (chrony 4.7's `opencommands`).
    #[arg(long, env = "CHRONYMOND_SOCKET", default_value = DEFAULT_SOCKET)]
    socket: Server,

    /// The database to write.
    #[arg(
        long,
        env = "CHRONYMOND_DATABASE",
        default_value = "/var/lib/chronymon/chronymon.sqlite"
    )]
    database: PathBuf,

    /// Seconds between polls.
    #[arg(
        long,
        env = "CHRONYMOND_INTERVAL",
        default_value = "1",
        value_parser = positive_seconds
    )]
    interval: Duration,

    /// Seconds between commits of what the polls write: one write to the
    /// disk for many, sparing an SD card, but the view lags by as much,
    /// and a crash loses as much.  Rounded up to whole polls; 0 commits
    /// every poll.
    #[arg(
        long,
        env = "CHRONYMOND_COMMIT_INTERVAL",
        default_value = "30",
        value_parser = seconds
    )]
    commit_interval: Duration,

    /// chronyd's configuration, for its `makestep` and its refclocks'
    /// locks; read again whenever chronyd restarts.  `none` for a
    /// chronyd configured on its command line or on another host.
    #[arg(
        long,
        env = "CHRONYMOND_CHRONY_CONFIG",
        default_value = "/etc/chrony/chrony.conf"
    )]
    chrony_config: ConfigSource,

    /// chronyd's log directory, read for what the control protocol does
    /// not give: every sample, refclocks, tempcomp, and history from
    /// before the daemon ran.
    #[arg(
        long,
        env = "CHRONYMOND_CHRONY_LOGS",
        default_value = "/var/log/chrony"
    )]
    chrony_logs: PathBuf,

    /// Seconds between reads of chronyd's logs.
    #[arg(
        long,
        env = "CHRONYMOND_LOG_INTERVAL",
        default_value = "10",
        value_parser = positive_seconds
    )]
    log_interval: Duration,

    /// PPS devices to watch for missed edges, comma-separated:
    /// `/dev/ppsN`, or `/dev/ptpN[:channel]`, a clock timestamping the
    /// pulse on a pin (chrony's `refclock PHC ...:extpps`), channel 0 by
    /// default.  A clock needs Linux 6.7 or later.
    #[arg(long, env = "CHRONYMOND_PPS", value_delimiter = ',')]
    pps: Vec<PpsDevice>,

    /// gpsd's address, `host[:port]`, port 2947 by default, to record
    /// its receivers' fix, satellites and dilutions of precision.  None
    /// by default.
    #[arg(long, env = "CHRONYMOND_GPSD")]
    gpsd: Option<GpsdAddress>,

    /// How often chronyd's client log is counted, seconds: its NTP
    /// clients, by IP version, those active within as long, and the
    /// busiest.  0 counts none.
    #[arg(long, env = "CHRONYMOND_CLIENTS_INTERVAL", default_value_t = 300)]
    clients_interval: u64,

    /// A IP-to-country database, the MMDB format (`DB-IP`'s free IP to Country
    /// Lite, or `GeoLite2` Country), to count the internet's NTP clients
    /// by country.  Read into memory at start: a country database, a few
    /// MB, rather than a city one.  None by default.
    #[arg(long, env = "CHRONYMOND_GEOIP")]
    geoip: Option<PathBuf>,

    /// The addresses the NTP Pool knows this server by, IPv4 or IPv6,
    /// comma-separated, to record each one's pool score
    /// (www.ntppool.org/scores/ADDRESS).  None by default, and nothing is
    /// fetched.
    #[arg(long, env = "CHRONYMOND_POOL_ADDRESS", value_delimiter = ',')]
    pool_address: Vec<IpAddr>,

    /// A `CenterClick` appliance to watch alone, in place of chronyd, for
    /// a dashboard of its own: `NAME=URL`, or a host name.  Its status
    /// is read every 30 s into the database, its client list every
    /// `--watch-clients-interval`; chronyd, its logs, PPS and gpsd are not
    /// read.
    #[arg(long, env = "CHRONYMOND_WATCH")]
    watch: Option<Appliance>,

    /// Seconds between reads of the watched appliance's client list,
    /// `/clientsjson`: tens of megabytes on a busy server.  0 reads it
    /// never, and the client counts come from its status.
    #[arg(
        long,
        env = "CHRONYMOND_WATCH_CLIENTS_INTERVAL",
        default_value_t = 3600
    )]
    watch_clients_interval: u64,

    /// Names to show the watched appliance's sources by, in place of the
    /// addresses its peer table gives: `ADDRESS=NAME`, comma-separated,
    /// such as the LAN's own servers'.  Others keep their addresses.
    #[arg(long, env = "CHRONYMOND_SOURCE_NAMES", value_delimiter = ',', value_parser = source_name)]
    source_names: Vec<(String, String)>,

    /// Other NTP servers to read the status of over HTTP, `CenterClick`'s
    /// NTP appliances: `NAME=URL`, comma-separated, such as
    /// `ntp1=http://10.0.50.11,ntp2=http://10.0.50.12`; a name the same
    /// as chronyd's source for it puts its offset beside it.  None by
    /// default.
    #[arg(long, env = "CHRONYMOND_APPLIANCES", value_delimiter = ',')]
    appliances: Vec<Appliance>,

    /// The GPS receiver's place, `LATITUDE,LONGITUDE` in degrees, for
    /// the GPS page's orbits when gpsd's TPVs give none.  Kept rounded
    /// to whole degrees.  None by default.
    #[arg(long, env = "CHRONYMOND_RECEIVER_PLACE")]
    receiver_place: Option<GpsdPlace>,

    /// Days of measurements kept: older rows are deleted hourly, a
    /// little at a time.  The journal, the pool's scores and the reports
    /// are kept whatever this says.  0 keeps all.
    #[arg(long, env = "CHRONYMOND_RETENTION_DAYS", default_value_t = 0)]
    retention_days: u64,

    /// chronyd's PID file, which tells a restart or a crash.
    #[arg(
        long,
        env = "CHRONYMOND_PID_FILE",
        default_value = "/run/chrony/chronyd.pid"
    )]
    pid_file: PathBuf,
}

/// One `ADDRESS=NAME` of `--source-names`.
fn source_name(text: &str) -> Result<(String, String), String> {
    match text.split_once('=') {
        Some((address, name)) if !address.trim().is_empty() && !name.trim().is_empty() => {
            Ok((address.trim().to_owned(), name.trim().to_owned()))
        }
        _ => Err(format!(
            "{text:?} is not ADDRESS=NAME, such as 192.0.2.10=ntp"
        )),
    }
}

/// The addresses as stored and said.
fn pool_names(addresses: &[IpAddr]) -> Vec<String> {
    addresses.iter().map(ToString::to_string).collect()
}

/// The pool's scores of `addresses` fetched, if any are named.
fn start_pool(addresses: &[IpAddr]) -> Result<Option<Pool>> {
    if addresses.is_empty() {
        return Ok(None);
    }
    eprintln!(
        "chronymond: recording the NTP Pool's score of {}",
        pool_names(addresses).join(", ")
    );
    Ok(Some(
        Pool::start(addresses).context("starting the pool threads")?,
    ))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let ran = match &cli.watch {
        Some(appliance) => watch::run(
            appliance,
            &watch::Options {
                database: cli.database.clone(),
                geoip: cli.geoip.clone(),
                clients_every: Duration::from_secs(cli.watch_clients_interval),
                retention_days: cli.retention_days,
                pool: cli.pool_address.clone(),
                source_names: cli.source_names.clone(),
            },
        ),
        None => run(&cli),
    };
    match ran {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("chronymond: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// What failed in reaching chronyd's socket, or setting up the client's.
fn io_kind(error: &ControlError) -> Option<ErrorKind> {
    match error {
        ControlError::Connect { source, .. } | ControlError::Socket { source, .. } => {
            Some(source.kind())
        }
        _ => None,
    }
}

fn refused(error: &ControlError) -> bool {
    io_kind(error) == Some(ErrorKind::PermissionDenied)
}

/// Whether the client's directory beside chronyd's socket could not be
/// made for a read-only file system: under systemd, `/run/chrony` made
/// after the daemon started, which its mount namespace has read-only.
/// Only a restart, with a new namespace, makes it writable.
fn read_only(error: &ControlError) -> bool {
    io_kind(error) == Some(ErrorKind::ReadOnlyFilesystem)
}

/// The reports a poll reads, as `opencommands` names them: what chronyd
/// must open for the daemon to use UDP.
const OPEN_COMMANDS: &str = "sources sourcestats sourcename tracking ntpdata selectdata";

/// Whether chronyd refused a report: over UDP, one it does not open.
fn unauthorized(error: &ControlError) -> bool {
    matches!(error, ControlError::Status(Status::Unauthorized))
}

/// An option's seconds, 0 or more: refused as clap refuses a malformed
/// option, with exit status 2, which systemd does not restart.
fn seconds(value: &str) -> Result<Duration, String> {
    value
        .parse()
        .ok()
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .ok_or_else(|| "must be 0 or a positive number of seconds".to_owned())
}

/// An option's seconds, more than 0, refused as [`seconds`] are.
fn positive_seconds(value: &str) -> Result<Duration, String> {
    seconds(value)
        .ok()
        .filter(|seconds| !seconds.is_zero())
        .ok_or_else(|| "must be a positive number of seconds".to_owned())
}

/// The least time between commits that events hasten, so that the pages
/// see them: those of a burst wait for the next commit.
const EVENT_COMMIT_SPACING: Duration = Duration::from_secs(5);

/// When the daemon commits the polls it writes.
#[derive(Debug)]
struct Commits {
    /// Polls per commit: 1 commits each as it is written, with no batch.
    every: u32,
    /// How long a batch may stay open, polls slow or not: chronyd not
    /// answering makes each poll its timeouts long.
    interval: Duration,
    /// Polls written since the last commit.
    polls: u32,
    /// Whether one of those wrote an event.
    event: bool,
    /// When the last commit was; none before the first, which is at once,
    /// so that a start shows at once.
    last: Option<Instant>,
}

impl Commits {
    /// Commits every `commit`, as whole polls of `poll`, rounded up.
    fn new(poll: Duration, commit: Duration) -> Self {
        // Saturating: so long an interval is never reached.
        let every = u32::try_from(commit.as_nanos().div_ceil(poll.as_nanos().max(1)))
            .unwrap_or(u32::MAX)
            .max(1);
        Self {
            every,
            interval: poll.saturating_mul(every),
            polls: 0,
            event: false,
            last: None,
        }
    }

    /// Whether polls are written in batches, not committed one by one.
    const fn batching(&self) -> bool {
        self.every > 1
    }

    /// Note a poll written at `now`, which wrote an event or not: whether
    /// to commit now.
    fn due(&mut self, event: bool, now: Instant) -> bool {
        self.polls += 1;
        self.event |= event;
        let due = self.last.is_none_or(|last| {
            let open = now.duration_since(last);
            self.polls >= self.every
                || open >= self.interval
                || (self.event && open >= EVENT_COMMIT_SPACING)
        });
        if due {
            self.polls = 0;
            self.event = false;
            self.last = Some(now);
        }
        due
    }
}

fn bad_lines(count: usize) -> String {
    if count == 0 {
        String::new()
    } else {
        format!(", {count} lines of no known layout skipped")
    }
}

/// What one run of the daemon carries from poll to poll, but its
/// database, which each poll's write borrows beside it.
struct Daemon<'a> {
    /// The options it was started with.
    cli: &'a Cli,
    /// chronyd's socket, as last connected; none after any failure.
    client: Option<Client>,
    /// chronyd's reports, read and recorded as they change.
    collector: Collector,
    /// The PPS devices watched for missed edges.
    pps: Pps,
    /// gpsd's receivers, if watched.
    gpsd: Option<Gpsd>,
    /// chronyd's client log, counted every so often.
    clients: Clients,
    /// The host's temperature, load, memory and traffic.
    health: Health,
    /// The NTP Pool's score, if asked for.
    pool: Option<Pool>,
    /// The other NTP servers' status, if any are named.
    appliances: Option<Appliances>,
    /// The days of measurements kept.
    retention: Retention,
    /// The clock's steps, told from its readings poll to poll.
    steps: Steps,
    /// chronyd's state as last told in the daemon's log; none before
    /// the first poll.
    state: Option<ChronydState>,
    /// What the watchers found wrong, as last recorded; none before the
    /// first poll, which records it whatever an earlier run left.
    troubles: Option<Vec<Trouble>>,
    /// chronyd's log files, each read as far as it was.
    ingest: Ingest,
    /// Time between polls.
    interval: Duration,
    /// When the polls are committed.
    commits: Commits,
    /// Time between reads of chronyd's logs.
    log_interval: Duration,
    /// When chronyd's logs were last read.
    logs_read: Instant,
}

/// Why the polling stopped, short of a failed write.
enum Stop {
    /// A signal.
    Signal,
    /// A fault only a restart, or a change to chronyd's configuration,
    /// fixes: the daemon stops as for a signal, then fails with this.
    Failed(String),
}

impl Daemon<'_> {
    /// Poll until a signal on `stopped` or a fault, writing the polls in
    /// batches if they are committed less often than made: the caller
    /// commits the one left open, if any.  A failed write is
    /// returned at once, with no stop recorded, so the next start
    /// records a crash.
    fn poll_until_stopped(&mut self, log: &mut Log, stopped: &mpsc::Receiver<()>) -> Result<Stop> {
        let batching = self.commits.batching();
        if batching {
            log.begin()?;
        }
        let mut next = Instant::now();
        loop {
            let stop = self.poll(log)?;
            if batching && self.commits.due(log.take_event(), Instant::now()) {
                log.commit()?;
                log.begin()?;
            }
            if let Some(stop) = stop {
                return Ok(stop);
            }
            next += self.interval;
            let now = Instant::now();
            if next < now {
                // Fell behind (a suspend, a slow disk): start again from
                // now rather than poll in a burst to catch up.
                next = now;
            }
            match stopped.recv_timeout(next - now) {
                Err(RecvTimeoutError::Timeout) => {}
                Ok(()) | Err(RecvTimeoutError::Disconnected) => return Ok(Stop::Signal),
            }
        }
    }

    /// One poll: read chronyd, record it and what the watchers saw, and
    /// chronyd's logs when due.  A fault that stops the daemon, if any.
    fn poll(&mut self, log: &mut Log) -> Result<Option<Stop>> {
        let at = Timestamp::now();
        let clocks = Reading::now();
        let mut counted = None;
        // A fresh socket after any failure: chronyd may have restarted.
        let read = match self
            .client
            .take()
            .map_or_else(|| Client::connect(&self.cli.socket), Ok)
        {
            Ok(mut connected) => {
                let read = self.collector.read(&mut connected);
                if read.is_ok() {
                    counted = self.clients.read(&mut connected);
                    self.client = Some(connected);
                }
                read
            }
            Err(e) => Err(e),
        };
        if let Err(e) = &read
            && read_only(e)
        {
            return Ok(Some(Stop::Failed(format!(
                "{e}: exiting, for a restart to find its directory writable"
            ))));
        }
        // Like refused permission, fatal: chronyd's configuration must
        // change.
        if let Err(e) = &read
            && unauthorized(e)
        {
            return Ok(Some(Stop::Failed(format!(
                "{e}: chronyd must open, in chrony.conf, `opencommands {OPEN_COMMANDS}` (chrony 4.7 on)"
            ))));
        }
        if let Err(e) = &read {
            let now = collect::state_of(e);
            if self.state != Some(now) {
                eprintln!("chronymond: chronyd {}: {e}", now.name());
            }
            self.state = Some(now);
        } else {
            if self.state.is_some_and(|state| state != ChronydState::Up) {
                eprintln!("chronymond: chronyd up");
            }
            self.state = Some(ChronydState::Up);
        }
        let process = host::chronyd(&self.cli.pid_file);
        let recorded = log.write(|batch| {
            self.collector.record(batch, at, read, process)?;
            for (when, kind, detail) in self.steps.observe(at, clocks, self.collector.take_step()) {
                eprintln!("chronymond: {}: {detail}", kind.name());
                batch.event(when, kind, None, Some(&detail))?;
            }
            self.pps.poll(batch, at)?;
            if let Some(gpsd) = self.gpsd.as_mut() {
                gpsd.poll(batch, at)?;
            }
            if let Some(count) = &counted {
                count.record(batch, at)?;
            }
            self.health.poll(batch, at)?;
            if let Some(pool) = &self.pool {
                pool.poll(batch)?;
            }
            if let Some(appliances) = &self.appliances {
                appliances.poll(batch)?;
            }
            self.retention.poll(batch, at)?;
            let now: Vec<Trouble> = self
                .pps
                .troubles()
                .into_iter()
                .chain(self.gpsd.as_ref().map(Gpsd::troubles).unwrap_or_default())
                .collect();
            if self.troubles.as_ref() != Some(&now) {
                batch.troubles(&now)?;
            }
            Ok(now)
        })?;
        self.troubles = Some(recorded);
        if self.logs_read.elapsed() >= self.log_interval {
            let scan = self.ingest.scan(log)?;
            if scan.bad_lines > 0 {
                eprintln!("chronymond: logs:{}", bad_lines(scan.bad_lines));
            }
            self.logs_read = Instant::now();
        }
        Ok(None)
    }
}

fn run(cli: &Cli) -> Result<()> {
    let interval = cli.interval;
    let log_interval = cli.log_interval;
    let commits = Commits::new(interval, cli.commit_interval);
    // Refused permission is fatal: no retry fixes the user the daemon
    // runs as.  Anything else -- chronyd not running yet -- is recorded
    // as chronyd down, and retried.
    let client = match Client::connect(&cli.socket) {
        Ok(client) => Some(client),
        Err(e) if refused(&e) => anyhow::bail!(
            "{e}: the daemon must run as chronyd's user (_chrony on Debian and Ubuntu) or root"
        ),
        Err(_) => None,
    };
    let mut log =
        Log::open(&cli.database).with_context(|| format!("opening {}", cli.database.display()))?;
    let collector = Collector::new(cli.chrony_config.clone());
    eprintln!(
        "chronymond: version {}, {} every {interval:?}, committed every {:?}, {}",
        env!("CARGO_PKG_VERSION"),
        cli.socket,
        commits.interval,
        collector.config()
    );
    let (pps, refused) = Pps::new(&cli.pps);
    for refusal in &refused {
        eprintln!("chronymond: {refusal}");
    }
    if !cli.pps.is_empty() {
        let names: Vec<String> = cli.pps.iter().map(ToString::to_string).collect();
        eprintln!("chronymond: watching PPS {}", names.join(", "));
    }
    let gpsd = match &cli.gpsd {
        Some(address) => {
            eprintln!("chronymond: watching gpsd at {address}");
            Some(Gpsd::start(address, cli.receiver_place).context("starting the gpsd thread")?)
        }
        None => None,
    };
    let geoip = match &cli.geoip {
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
    let pool = start_pool(&cli.pool_address)?;
    if !cli.pool_address.is_empty() {
        log.write(|batch| batch.pool_addresses(&pool_names(&cli.pool_address)))?;
    }

    let appliances = if cli.appliances.is_empty() {
        None
    } else {
        let names: Vec<&str> = cli.appliances.iter().map(Appliance::name).collect();
        eprintln!("chronymond: reading the status of {}", names.join(", "));
        Some(Appliances::start(cli.appliances.clone()).context("starting the appliances thread")?)
    };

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

    let host = Host {
        boot_id: host::boot_id(),
        kernel_crash_recorded: host::kernel_crash_recorded(),
    };
    log.write(|batch| {
        let at = Timestamp::now();
        lifecycle::start(batch, at, &host)?;
        batch.poll_interval(at, interval.as_secs_f64())?;
        batch.commit_interval(commits.interval.as_secs_f64())
    })?;

    // The backfill: everything in chronyd's logs not yet recorded.
    let mut ingest = Ingest::new(cli.chrony_logs.clone());
    let backfill = ingest.scan(&mut log)?;
    eprintln!(
        "chronymond: {} lines from {} log files in {}{}",
        backfill.lines,
        backfill.files,
        cli.chrony_logs.display(),
        bad_lines(backfill.bad_lines)
    );

    let mut daemon = Daemon {
        cli,
        client,
        collector,
        pps,
        gpsd,
        clients: Clients::new(Duration::from_secs(cli.clients_interval), geoip),
        health: Health::new(health::Sources::default()),
        pool,
        appliances,
        retention: Retention::new(cli.retention_days),
        steps: Steps::default(),
        state: None,
        troubles: None,
        ingest,
        interval,
        commits,
        log_interval,
        logs_read: Instant::now(),
    };
    let ended = daemon
        .poll_until_stopped(&mut log, &stopped)
        .and_then(|ending| {
            // What chronyd logged since the last read.
            daemon.ingest.scan(&mut log)?;
            let system_stopping = host::system_stopping();
            log.write(|batch| lifecycle::stop(batch, Timestamp::now(), system_stopping))?;
            Ok(ending)
        });
    // Every way out commits the batch: after a failed write, the polls
    // before it.
    let committed = log.commit();
    let ending = match ended {
        Ok(ending) => {
            committed?;
            ending
        }
        Err(e) => {
            if let Err(lost) = committed {
                eprintln!("chronymond: {lost}");
            }
            return Err(e);
        }
    };
    if let Stop::Failed(e) = ending {
        anyhow::bail!(e);
    }
    eprintln!("chronymond: stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commits_every_so_many_polls_the_first_at_once() {
        let second = Duration::from_secs(1);
        let start = Instant::now();
        let mut commits = Commits::new(second, Duration::from_millis(2500));
        assert!(commits.batching());
        assert_eq!(commits.interval, Duration::from_secs(3));
        let due: Vec<bool> = (0..7)
            .map(|poll| commits.due(false, start + second * poll))
            .collect();
        assert_eq!(due, [true, false, false, true, false, false, true]);
        assert!(!Commits::new(second, Duration::ZERO).batching());
        assert!(!Commits::new(second, Duration::from_millis(500)).batching());
        // Not 7.000000000000001 polls, as in floating point.
        assert_eq!(
            Commits::new(Duration::from_millis(300), Duration::from_millis(2100)).every,
            7
        );
    }

    #[test]
    fn commits_on_time_however_slow_the_polls() {
        let second = Duration::from_secs(1);
        let start = Instant::now();
        let mut commits = Commits::new(second, Duration::from_secs(30));
        assert!(commits.due(false, start));
        // chronyd not answering: each poll takes its 3 s of timeouts.
        let due: Vec<bool> = (1..=10)
            .map(|poll| commits.due(false, start + second * 3 * poll))
            .collect();
        assert_eq!(due.iter().position(|&due| due), Some(9));
    }

    #[test]
    fn an_event_hastens_a_commit_but_not_too_soon() {
        let second = Duration::from_secs(1);
        let start = Instant::now();
        let mut commits = Commits::new(second, Duration::from_secs(30));
        let mut due = |poll: u32, event: bool| commits.due(event, start + second * poll);
        assert!(due(0, false));
        // An event 2 s after a commit waits for 5 s to have passed.
        assert!(!due(1, false));
        assert!(!due(2, true));
        assert!(!due(4, false));
        assert!(due(5, false));
        assert!(!due(6, false));
        assert!(due(10, true));
    }

    #[test]
    fn refuses_negative_seconds_and_zero_where_it_means_nothing() {
        assert_eq!(seconds("0"), Ok(Duration::ZERO));
        assert_eq!(seconds("2.5"), Ok(Duration::from_millis(2500)));
        assert_eq!(positive_seconds("0.5"), Ok(Duration::from_millis(500)));
        for refused in ["-1", "nan", "inf", "soon"] {
            assert!(seconds(refused).is_err(), "{refused}");
            assert!(positive_seconds(refused).is_err(), "{refused}");
        }
        assert!(positive_seconds("0").is_err());
    }
}
