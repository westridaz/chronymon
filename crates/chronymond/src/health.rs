//! The host's health, read from /sys and /proc once a minute: its CPU's
//! temperature, load, memory and network traffic.

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use chronymon_log::writer::Batch;
use chronymon_log::writer::HostHealth;
use jiff::Timestamp;

/// How often the host's health is read and recorded.
const EVERY: Duration = Duration::from_secs(60);

/// The kernel's files the health is read from.
#[derive(Debug, Clone)]
pub(crate) struct Sources {
    /// A thermal zone's temperature, millidegrees Celsius.
    pub(crate) temperature: PathBuf,
    pub(crate) loadavg: PathBuf,
    pub(crate) meminfo: PathBuf,
    pub(crate) net_dev: PathBuf,
}

impl Default for Sources {
    fn default() -> Self {
        Self {
            temperature: PathBuf::from("/sys/class/thermal/thermal_zone0/temp"),
            loadavg: PathBuf::from("/proc/loadavg"),
            meminfo: PathBuf::from("/proc/meminfo"),
            net_dev: PathBuf::from("/proc/net/dev"),
        }
    }
}

/// Reads the host's health when due.
#[derive(Debug)]
pub(crate) struct Health {
    sources: Sources,
    /// When last read; none before the first poll.
    read: Option<Instant>,
}

impl Health {
    pub(crate) const fn new(sources: Sources) -> Self {
        Self {
            sources,
            read: None,
        }
    }

    /// Record the host's health at `at`, if [`EVERY`] has passed.  A
    /// host without /proc's files records nothing.
    pub(crate) fn poll(
        &mut self,
        batch: &Batch<'_>,
        at: Timestamp,
    ) -> chronymon_log::error::Result<()> {
        if self.read.is_some_and(|read| read.elapsed() < EVERY) {
            return Ok(());
        }
        self.read = Some(Instant::now());
        match read(&self.sources) {
            Some(health) => batch.host_health(at, &health),
            None => Ok(()),
        }
    }
}

fn text(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

/// The host's health from `sources`, or none without a load average.
fn read(sources: &Sources) -> Option<HostHealth> {
    let load = loadavg(&text(&sources.loadavg)?)?;
    let (memory_total, memory_available) =
        text(&sources.meminfo).map_or((None, None), |m| meminfo(&m));
    let (rx_bytes, tx_bytes) = text(&sources.net_dev).map_or((0, 0), |n| net_dev(&n));
    Some(HostHealth {
        cpu_temperature: text(&sources.temperature).and_then(|t| temperature(&t)),
        load,
        memory_total,
        memory_available,
        rx_bytes,
        tx_bytes,
    })
}

/// A thermal zone's millidegrees as degrees.
fn temperature(text: &str) -> Option<f64> {
    text.trim().parse::<f64>().ok().map(|milli| milli / 1000.0)
}

/// /proc/loadavg's first three fields.
fn loadavg(text: &str) -> Option<[f64; 3]> {
    let mut fields = text.split_whitespace().map(str::parse::<f64>);
    Some([
        fields.next()?.ok()?,
        fields.next()?.ok()?,
        fields.next()?.ok()?,
    ])
}

/// /proc/meminfo's `MemTotal` and `MemAvailable`, in bytes.
fn meminfo(text: &str) -> (Option<u64>, Option<u64>) {
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|rest| {
                rest.trim()
                    .trim_end_matches("kB")
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
            .map(|kibibytes| kibibytes * 1024)
    };
    (field("MemTotal:"), field("MemAvailable:"))
}

/// /proc/net/dev's bytes received and sent, every interface but
/// loopback added up.
fn net_dev(text: &str) -> (u64, u64) {
    // Receive bytes is a line's first field after the name, transmit
    // bytes its ninth.
    const TRANSMIT_BYTES: usize = 8;
    text.lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.trim() != "lo")
        .filter_map(|(_, fields)| {
            let fields: Vec<u64> = fields
                .split_whitespace()
                .map(|f| f.parse().unwrap_or(0))
                .collect();
            Some((*fields.first()?, *fields.get(TRANSMIT_BYTES)?))
        })
        .fold((0, 0), |(rx, tx), (r, t)| {
            (rx.saturating_add(r), tx.saturating_add(t))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_kernels_files() {
        assert_eq!(temperature("51540\n"), Some(51.54));
        assert_eq!(
            loadavg("0.52 0.41 0.30 2/310 4417\n"),
            Some([0.52, 0.41, 0.30])
        );
        assert_eq!(loadavg(""), None);
        let meminfo_text =
            "MemTotal:        3881932 kB\nMemFree:  100 kB\nMemAvailable:    3041244 kB\n";
        assert_eq!(
            meminfo(meminfo_text),
            (Some(3_881_932 * 1024), Some(3_041_244 * 1024))
        );
        let net = "Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:  900 9 0 0 0 0 0 0  900 9 0 0 0 0 0 0
  eth0: 1000 10 0 0 0 0 0 0 2000 20 0 0 0 0 0 0
 wlan0:   50 1 0 0 0 0 0 0   70 1 0 0 0 0 0 0
";
        assert_eq!(net_dev(net), (1050, 2070));
    }
}
