//! `/metrics`, the latest of everything recorded in Prometheus's text
//! format, for Prometheus, Grafana and the like; and `/healthz`, one
//! verdict for an uptime checker.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::Result;
use chronymon_log::reader::PoolMonitorRow;
use chronymon_log::reader::Reader;
use chronymon_log::reader::Values;
use serde_json::Value;
use serde_json::json;

use crate::api;
use crate::traffic::seconds;

/// The metrics being written, each family's `HELP` and `TYPE` once.
struct Metrics {
    text: String,
    declared: Vec<&'static str>,
}

impl Metrics {
    const fn new() -> Self {
        Self {
            text: String::new(),
            declared: Vec::new(),
        }
    }

    /// One sample of `name`, a `kind` (`gauge` or `counter`), with
    /// `labels`.
    fn sample(
        &mut self,
        name: &'static str,
        kind: &str,
        help: &str,
        labels: &[(&str, &str)],
        value: f64,
    ) {
        if !value.is_finite() {
            return;
        }
        if !self.declared.contains(&name) {
            self.declared.push(name);
            let _ = writeln!(self.text, "# HELP {name} {help}");
            let _ = writeln!(self.text, "# TYPE {name} {kind}");
        }
        let labels = if labels.is_empty() {
            String::new()
        } else {
            let pairs: Vec<String> = labels
                .iter()
                .map(|(k, v)| format!("{k}=\"{}\"", escaped(v)))
                .collect();
            format!("{{{}}}", pairs.join(","))
        };
        let _ = writeln!(self.text, "{name}{labels} {value}");
    }

    fn gauge(&mut self, name: &'static str, help: &str, value: f64) {
        self.sample(name, "gauge", help, &[], value);
    }

    fn counter(&mut self, name: &'static str, help: &str, value: f64) {
        self.sample(name, "counter", help, &[], value);
    }
}

/// A label value with Prometheus's escapes.
fn escaped(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn value_of(values: &Values, name: &str) -> Option<f64> {
    values.iter().find(|(k, _)| *k == name).map(|(_, v)| *v)
}

fn flag(on: bool) -> f64 {
    if on { 1.0 } else { 0.0 }
}

/// What the daemon last saw, for both answers.
struct Verdict {
    /// Seconds since the daemon last polled.
    age: Option<f64>,
    stale: bool,
    chronyd_up: bool,
    synchronized: bool,
    on_backups: bool,
}

fn verdict(reader: &Reader) -> Result<Verdict> {
    let now = api::now();
    let status = reader.status()?;
    let age = status.as_ref().map(|s| now - seconds(s.polled_at));
    let limit = api::stale_after(reader.poll_interval()?, reader.commit_interval()?);
    let tracking = reader.latest_tracking()?;
    let sources = reader.sources()?;
    let paired: Vec<String> = reader
        .refclock_locks()?
        .iter()
        .map(|lock| lock.locked_to.to_string())
        .collect();
    Ok(Verdict {
        age,
        stale: age.is_none_or(|age| age > limit),
        chronyd_up: status.is_some_and(|s| s.state == "up"),
        synchronized: tracking
            .is_some_and(|t| t.reference_time != 0 && t.leap != "unsynchronized" && !t.local()),
        on_backups: api::on_backups(&sources, &paired),
    })
}

fn metrics_of(reader: &Reader) -> Result<String> {
    let mut m = Metrics::new();
    let v = verdict(reader)?;
    m.gauge(
        "chronymon_up",
        "1 if chronymond polled chronyd recently.",
        flag(!v.stale),
    );
    if let Some(age) = v.age {
        m.gauge(
            "chronymon_poll_age_seconds",
            "Seconds since chronymond last polled chronyd.",
            age,
        );
    }
    m.gauge(
        "chrony_up",
        "1 if chronyd answered chronymond's last poll.",
        flag(v.chronyd_up),
    );
    m.gauge(
        "chrony_synchronized",
        "1 if chronyd is synchronized to a source.",
        flag(v.synchronized),
    );
    m.gauge(
        "chrony_on_backups",
        "1 if chronyd is synchronized to other than its own refclocks.",
        flag(v.on_backups),
    );

    if let Some(t) = reader.latest_tracking()? {
        m.gauge(
            "chrony_tracking_stratum",
            "chronyd's stratum.",
            t.stratum as f64,
        );
        if t.reference_time != 0 {
            m.gauge(
                "chrony_tracking_reference_timestamp_seconds",
                "When chronyd last updated the clock, unix seconds.",
                seconds(t.reference_time),
            );
        }
        let reference = format!("{:08X}", t.reference_id);
        m.sample(
            "chrony_tracking_info",
            "gauge",
            "chronyd's reference and leap status.",
            &[
                ("reference_id", &reference),
                ("reference", &t.reference_address),
                ("leap", &t.leap),
            ],
            1.0,
        );
        for (column, name, help) in [
            (
                "current_correction",
                "chrony_tracking_system_time_seconds",
                "The system clock's offset from NTP time; positive is slow.",
            ),
            (
                "last_offset",
                "chrony_tracking_last_offset_seconds",
                "The offset at the last clock update.",
            ),
            (
                "rms_offset",
                "chrony_tracking_rms_offset_seconds",
                "The long-term average offset.",
            ),
            (
                "frequency",
                "chrony_tracking_frequency_ppm",
                "The clock's frequency error, ppm.",
            ),
            (
                "residual_frequency",
                "chrony_tracking_residual_frequency_ppm",
                "The residual frequency of the reference, ppm.",
            ),
            (
                "skew",
                "chrony_tracking_skew_ppm",
                "The estimated error bound on the frequency, ppm.",
            ),
            (
                "root_delay",
                "chrony_tracking_root_delay_seconds",
                "The network delay to the stratum 1 at the root.",
            ),
            (
                "root_dispersion",
                "chrony_tracking_root_dispersion_seconds",
                "The dispersion accumulated to the root.",
            ),
            (
                "last_update_interval",
                "chrony_tracking_update_interval_seconds",
                "The interval between the last two clock updates.",
            ),
        ] {
            if let Some(value) = value_of(&t.values, column) {
                m.gauge(name, help, value);
            }
        }
    }

    for source in reader.sources()?.into_iter().filter(|s| !s.removed) {
        let name = source
            .name
            .clone()
            .unwrap_or_else(|| source.address.clone());
        let Some((state, values)) = &source.report else {
            continue;
        };
        // The state on an info series of its own: on every series, each
        // change of state would start new ones.
        let labels = [
            ("source", name.as_str()),
            ("address", source.address.as_str()),
            ("mode", source.mode.as_str()),
        ];
        let mut info = labels.to_vec();
        info.push(("state", state.as_str()));
        m.sample(
            "chrony_source_info",
            "gauge",
            "A source and its selection state.",
            &info,
            1.0,
        );
        m.sample(
            "chrony_source_selected",
            "gauge",
            "1 for the source chronyd selected.",
            &labels,
            flag(state == "selected"),
        );
        for (column, metric, help) in [
            (
                "latest_measurement",
                "chrony_source_offset_seconds",
                "The source's last sample's offset, adjusted.",
            ),
            (
                "latest_measurement_error",
                "chrony_source_error_seconds",
                "The last sample's error bound.",
            ),
            (
                "reachability",
                "chrony_source_reachability",
                "The source's last 8 polls, a bit each, set if answered.",
            ),
            ("stratum", "chrony_source_stratum", "The source's stratum."),
            (
                "poll",
                "chrony_source_poll_log2_seconds",
                "The source's polling interval, log2 seconds.",
            ),
        ] {
            if let Some(value) = value_of(values, column) {
                m.sample(metric, "gauge", help, &labels, value);
            }
        }
    }

    if let Some(c) = reader.latest_server_counts()? {
        m.counter(
            "chrony_server_ntp_requests_received_total",
            "NTP requests chronyd received since it started.",
            c.ntp_received as f64,
        );
        m.counter(
            "chrony_server_ntp_requests_dropped_total",
            "NTP requests chronyd dropped by rate limiting.",
            c.ntp_dropped as f64,
        );
        m.counter(
            "chrony_server_ntp_authenticated_total",
            "Authenticated NTP requests.",
            c.ntp_authenticated as f64,
        );
        m.counter(
            "chrony_server_ntp_interleaved_total",
            "NTP requests in interleaved mode.",
            c.ntp_interleaved as f64,
        );
        m.counter(
            "chrony_server_nts_ke_accepted_total",
            "NTS-KE connections accepted.",
            c.nts_ke_accepted as f64,
        );
        if let Some(sent) = c.responses_sent {
            m.counter(
                "chrony_server_ntp_responses_sent_total",
                "NTP responses chronyd sent since it started (chrony 4.4 on).",
                sent as f64,
            );
        }
    }

    if let Some(c) = reader.latest_client_counts()? {
        m.gauge(
            "chrony_clients",
            "NTP clients in chronyd's client log.",
            c.clients as f64,
        );
        m.gauge(
            "chrony_clients_active",
            "NTP clients whose last request was within the count's window.",
            c.active as f64,
        );
        m.sample(
            "chrony_clients_by_family",
            "gauge",
            "NTP clients in chronyd's client log, by IP version.",
            &[("family", "ipv4")],
            c.ipv4 as f64,
        );
        m.sample(
            "chrony_clients_by_family",
            "gauge",
            "NTP clients in chronyd's client log, by IP version.",
            &[("family", "ipv6")],
            c.ipv6 as f64,
        );
        if let (Some(local), Some(local_active)) = (c.local, c.local_active) {
            m.gauge(
                "chrony_clients_local",
                "NTP clients in the log on the LAN.",
                local as f64,
            );
            m.gauge(
                "chrony_clients_local_active",
                "NTP clients on the LAN active within the count's window.",
                local_active as f64,
            );
        }
    }

    if let Some(h) = reader.latest_host_health()? {
        if let Some(t) = h.cpu_temperature {
            m.gauge("host_cpu_temperature_celsius", "The CPU's temperature.", t);
        }
        m.gauge("host_load1", "The 1-minute load average.", h.load[0]);
        m.gauge("host_load5", "The 5-minute load average.", h.load[1]);
        m.gauge("host_load15", "The 15-minute load average.", h.load[2]);
        if let Some(total) = h.memory_total {
            m.gauge("host_memory_total_bytes", "Memory in total.", total as f64);
        }
        if let Some(available) = h.memory_available {
            m.gauge(
                "host_memory_available_bytes",
                "Memory available.",
                available as f64,
            );
        }
        m.counter(
            "host_network_receive_bytes_total",
            "Bytes received on every interface but loopback since boot.",
            h.rx_bytes as f64,
        );
        m.counter(
            "host_network_transmit_bytes_total",
            "Bytes sent on every interface but loopback since boot.",
            h.tx_bytes as f64,
        );
    }

    let constellations = reader.latest_constellations()?;
    for g in reader.gnss_latest()? {
        let device = [("device", g.device.as_str())];
        m.sample(
            "gnss_fix_mode",
            "gauge",
            "gpsd's fix mode: 0 unknown, 1 none, 2 2D, 3 3D.",
            &device,
            g.mode as f64,
        );
        m.sample(
            "gnss_time_fix",
            "gauge",
            "1 if the receiver has a surveyed-in position (TPV status 7).",
            &device,
            flag(g.status == Some(7)),
        );
        if let Some(used) = g.satellites_used {
            m.sample(
                "gnss_satellites_used",
                "gauge",
                "Satellites the receiver uses.",
                &device,
                used as f64,
            );
        }
        if let Some(seen) = g.satellites_seen {
            m.sample(
                "gnss_satellites_seen",
                "gauge",
                "Satellites the receiver sees.",
                &device,
                seen as f64,
            );
        }
        if let Some(pdop) = g.pdop {
            m.sample(
                "gnss_pdop",
                "gauge",
                "Position dilution of precision.",
                &device,
                pdop,
            );
        }
        if let Some(tdop) = g.tdop {
            m.sample(
                "gnss_tdop",
                "gauge",
                "Time dilution of precision.",
                &device,
                tdop,
            );
        }
        for c in constellations.iter().filter(|c| c.device == g.device) {
            let labels = [
                ("device", g.device.as_str()),
                ("constellation", c.name.as_str()),
            ];
            m.sample(
                "gnss_constellation_satellites_seen",
                "gauge",
                "Satellites seen, by constellation.",
                &labels,
                c.seen as f64,
            );
            m.sample(
                "gnss_constellation_satellites_used",
                "gauge",
                "Satellites used, by constellation.",
                &labels,
                c.used as f64,
            );
            if let Some(snr) = c.snr_used_mean {
                m.sample(
                    "gnss_constellation_snr_used_dbhz",
                    "gauge",
                    "Mean signal-to-noise ratio of the satellites used, dB-Hz.",
                    &labels,
                    snr,
                );
            }
        }
    }

    // Each metric's samples together, an address each, as the format
    // asks.
    let scores = reader.latest_pool_scores()?;
    for score in &scores {
        m.sample(
            "ntppool_score",
            "gauge",
            "The NTP Pool's score of this server, by the address it knows it by.",
            &[("address", &score.address)],
            score.score,
        );
    }
    for score in &scores {
        m.sample(
            "ntppool_score_timestamp_seconds",
            "gauge",
            "When the NTP Pool scored it, unix seconds.",
            &[("address", &score.address)],
            seconds(score.at),
        );
    }
    let monitors: Vec<PoolMonitorRow> = reader
        .pool_monitors()?
        .into_iter()
        .filter(|m| m.kind == "monitor")
        .collect();
    let labels = |monitor: &PoolMonitorRow| {
        [
            ("address", monitor.address.clone()),
            ("monitor", monitor.name.clone()),
            ("status", monitor.status.clone()),
        ]
    };
    for monitor in &monitors {
        if let Some(score) = monitor.score {
            let owned = labels(monitor);
            let labels: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
            m.sample(
                "ntppool_monitor_score",
                "gauge",
                "Each NTP Pool monitor's score of this server.",
                &labels,
                score,
            );
        }
    }
    for monitor in &monitors {
        if let Some(offset) = monitor.offset {
            let owned = labels(monitor);
            let labels: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
            m.sample(
                "ntppool_monitor_offset_seconds",
                "gauge",
                "The offset each monitor last measured.",
                &labels,
                offset,
            );
        }
    }
    Ok(m.text)
}

/// `/metrics`.
pub(crate) fn metrics(path: &Path) -> Result<String> {
    api::read_database(path, metrics_of)
}

/// `/healthz`: whether all is well -- chronymond polling, chronyd up
/// and synchronized, and not on backups -- and each check.
pub(crate) fn healthz(path: &Path) -> (bool, Value) {
    match api::read_database(path, verdict) {
        Ok(v) => {
            let ok = !v.stale && v.chronyd_up && v.synchronized && !v.on_backups;
            (
                ok,
                json!({
                    "ok": ok,
                    "chronymond_polling": !v.stale,
                    "chronyd_up": v.chronyd_up,
                    "synchronized": v.synchronized,
                    "on_backups": v.on_backups,
                    "poll_age": v.age,
                }),
            )
        }
        Err(e) => (false, json!({ "ok": false, "error": format!("{e:#}") })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_each_family_once_with_escaped_labels() {
        let mut m = Metrics::new();
        m.sample("x", "gauge", "An x.", &[("source", "a\"b")], 1.0);
        m.sample("x", "gauge", "An x.", &[("source", "c")], 2.0);
        m.gauge("y", "A y.", f64::NAN);
        assert_eq!(
            m.text,
            "# HELP x An x.\n# TYPE x gauge\nx{source=\"a\\\"b\"} 1\nx{source=\"c\"} 2\n"
        );
    }
}
