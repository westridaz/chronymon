//! `/api/traffic`: what chronyd served and what it asked of its
//! sources, as rates over a range.
//!
//! The daemon records counters, not traffic: chronyd's server counters
//! (`server_stats`) at most a minute apart while they change, and each
//! NTP source's requests sent with every packet from it (`ntp_sample`).
//! Traffic is the difference between two rows, spread evenly over the
//! time between them, so a quiet hour with no rows still counts as an
//! hour.  A counter that went back is chronyd started again: that
//! interval is left out rather than taken for traffic.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use chronymon_log::reader::Reader;
use chronymon_log::reader::ServerCounts;
use chronymon_log::reader::Transmitted;
use serde_json::Value;
use serde_json::json;

use crate::api;

/// The range when none is asked for: a day.
pub(crate) const DEFAULT_RANGE: f64 = 86_400.0;
/// About how many buckets a range is cut into.
const DEFAULT_BUCKETS: f64 = 240.0;
/// Bucket widths, seconds: the narrowest at least the range over
/// [`DEFAULT_BUCKETS`].  Never under a minute, the daemon's spacing.
const WIDTHS: [f64; 10] = [
    60.0, 300.0, 600.0, 1800.0, 3600.0, 7200.0, 21_600.0, 43_200.0, 86_400.0, 604_800.0,
];
/// The shortest interval a peak rate is taken from, seconds: a pair of
/// rows written close together, at a reset, says little.
const PEAK_INTERVAL: f64 = 30.0;

const NANOSECONDS: f64 = 1e9;

pub(crate) fn seconds(stored: i64) -> f64 {
    stored as f64 / NANOSECONDS
}

/// The bucket width for a range of `span` seconds.
fn width(span: f64) -> f64 {
    let wanted = span / DEFAULT_BUCKETS;
    WIDTHS
        .into_iter()
        .find(|w| *w >= wanted)
        .unwrap_or(WIDTHS[WIDTHS.len() - 1])
}

/// A range cut into buckets, each summing what fell in it.
#[derive(Debug, Clone)]
pub(crate) struct Grid {
    pub(crate) from: f64,
    pub(crate) to: f64,
    pub(crate) width: f64,
}

impl Grid {
    pub(crate) fn new(from: f64, to: f64) -> Self {
        // Aligned to the width, so a bucket of an hour is an hour of
        // the clock.
        let width = width(to - from);
        let from = (from / width).floor() * width;
        Self { from, to, width }
    }

    pub(crate) fn len(&self) -> usize {
        (((self.to - self.from) / self.width).ceil().max(1.0)) as usize
    }

    /// The bucket `t`, unix seconds, falls in, if inside the grid.
    pub(crate) fn index(&self, t: f64) -> Option<usize> {
        if t < self.from || t > self.to {
            return None;
        }
        let i = ((t - self.from) / self.width).floor() as usize;
        Some(i.min(self.len() - 1))
    }

    /// Each bucket's start, unix seconds.
    pub(crate) fn starts(&self) -> Vec<f64> {
        (0..self.len())
            .map(|i| self.from + i as f64 * self.width)
            .collect()
    }

    /// `amount`, spread evenly over `a` to `b`, added to `sums`, and the
    /// time it covered to `covered`: only the part inside the grid.
    fn spread(&self, a: f64, b: f64, amount: f64, sums: &mut [f64], covered: &mut [f64]) {
        if b <= a {
            return;
        }
        let rate = amount / (b - a);
        let first = ((a.max(self.from) - self.from) / self.width)
            .floor()
            .max(0.0) as usize;
        for i in first..sums.len() {
            let lo = self.from + i as f64 * self.width;
            let hi = lo + self.width;
            if lo >= b {
                break;
            }
            let overlap = b.min(hi).min(self.to) - a.max(lo);
            if overlap > 0.0 {
                sums[i] += rate * overlap;
                covered[i] += overlap;
            }
        }
    }

    /// How much of `a` to `b` is inside the range.
    fn inside(&self, a: f64, b: f64) -> f64 {
        if b <= a {
            return 0.0;
        }
        (b.min(self.to) - a.max(self.from)).max(0.0) / (b - a)
    }
}

/// Per second, or null where nothing was known.
pub(crate) fn rates(sums: &[f64], covered: &[f64]) -> Vec<Value> {
    sums.iter()
        .zip(covered)
        .map(|(s, c)| if *c > 0.0 { json!(s / c) } else { Value::Null })
        .collect()
}

/// One served counter over the grid.
pub(crate) struct Series {
    pub(crate) sums: Vec<f64>,
    pub(crate) covered: Vec<f64>,
    pub(crate) total: f64,
}

impl Series {
    pub(crate) fn new(n: usize) -> Self {
        Self {
            sums: vec![0.0; n],
            covered: vec![0.0; n],
            total: 0.0,
        }
    }

    pub(crate) fn add(&mut self, grid: &Grid, a: f64, b: f64, amount: f64) {
        grid.spread(a, b, amount, &mut self.sums, &mut self.covered);
        self.total += amount * grid.inside(a, b);
    }
}

/// Requests received, responses sent and requests dropped over `grid`,
/// from consecutive rows of the server counters.
fn served(grid: &Grid, rows: &[ServerCounts]) -> Value {
    let n = grid.len();
    let (mut received, mut sent, mut dropped) = (Series::new(n), Series::new(n), Series::new(n));
    let mut peak: Option<(f64, f64)> = None;
    let mut counts_sent = false;
    for pair in rows.windows(2) {
        let (before, now) = (&pair[0], &pair[1]);
        let reset = now.ntp_received < before.ntp_received
            || now.ntp_dropped < before.ntp_dropped
            || matches!((before.responses_sent, now.responses_sent),
                (Some(b), Some(n)) if n < b);
        if reset {
            continue;
        }
        let (a, b) = (seconds(before.at), seconds(now.at));
        let got = (now.ntp_received - before.ntp_received) as f64;
        received.add(grid, a, b, got);
        dropped.add(grid, a, b, (now.ntp_dropped - before.ntp_dropped) as f64);
        if let (Some(was), Some(is)) = (before.responses_sent, now.responses_sent) {
            sent.add(grid, a, b, (is - was) as f64);
            counts_sent = true;
        }
        if b - a >= PEAK_INTERVAL && grid.inside(a, b) > 0.0 {
            let rate = got / (b - a);
            if peak.is_none_or(|(r, _)| rate > r) {
                peak = Some((rate, b));
            }
        }
    }
    json!({
        "received": rates(&received.sums, &received.covered),
        "sent": if counts_sent { json!(rates(&sent.sums, &sent.covered)) } else { Value::Null },
        "dropped": rates(&dropped.sums, &dropped.covered),
        "totals": {
            // Seconds of the range with counters either side: what an
            // average is over, not the whole range.
            "covered": received.covered.iter().sum::<f64>(),
            "received": received.total.round(),
            "sent": counts_sent.then(|| sent.total.round()),
            "dropped": dropped.total.round(),
        },
        "peak": peak.map(|(rate, at)| json!({ "rate": rate, "at": at })),
    })
}

/// Requests sent to each NTP source over `grid`, per hour, from each
/// source's consecutive packets.
fn upstream(grid: &Grid, rows: &[Transmitted], names: &BTreeMap<i64, String>) -> Value {
    let n = grid.len();
    let mut by_source: BTreeMap<i64, Series> = BTreeMap::new();
    for pair in rows.windows(2) {
        let (before, now) = (&pair[0], &pair[1]);
        if before.source_id != now.source_id || now.total < before.total {
            continue;
        }
        by_source
            .entry(now.source_id)
            .or_insert_with(|| Series::new(n))
            .add(
                grid,
                seconds(before.at),
                seconds(now.at),
                (now.total - before.total) as f64,
            );
    }
    Value::Array(
        by_source
            .into_iter()
            .filter(|(_, s)| s.total > 0.0)
            .map(|(id, s)| {
                let per_hour: Vec<Value> = rates(&s.sums, &s.covered)
                    .into_iter()
                    .map(|v| v.as_f64().map_or(Value::Null, |r| json!(r * 3600.0)))
                    .collect();
                json!({
                    "id": id,
                    "name": names.get(&id),
                    "sent": s.total.round(),
                    "per_hour": per_hour,
                })
            })
            .collect(),
    )
}

fn latest(counts: Option<ServerCounts>) -> Value {
    counts.map_or(Value::Null, |c| {
        json!({
            "at": seconds(c.at),
            "received": c.ntp_received,
            "sent": c.responses_sent,
            "dropped": c.ntp_dropped,
            "authenticated": c.ntp_authenticated,
            "interleaved": c.ntp_interleaved,
            "nts_ke_accepted": c.nts_ke_accepted,
        })
    })
}

fn traffic_of(reader: &Reader, from: Option<f64>, to: f64) -> Result<Value> {
    let latest_counts = reader.latest_server_counts()?;
    // `all`, from 0: from the first row.
    let from = match from {
        Some(from) if from > 0.0 => from,
        Some(_) => reader
            .server_counts(0.0, to)?
            .first()
            .map_or(to - DEFAULT_RANGE, |c| seconds(c.at)),
        None => to - DEFAULT_RANGE,
    };
    let grid = Grid::new(from, to);
    let names: BTreeMap<i64, String> = reader
        .sources()?
        .into_iter()
        .map(|s| (s.id, s.name.filter(|n| !n.is_empty()).unwrap_or(s.address)))
        .collect();
    let mut value = served(&grid, &reader.server_counts(grid.from, to)?);
    value["upstream"] = upstream(&grid, &reader.transmitted(grid.from, to)?, &names);
    value["t"] = json!(grid.starts());
    value["width"] = json!(grid.width);
    value["from"] = json!(from);
    value["to"] = json!(to);
    value["latest"] = latest(latest_counts);
    Ok(value)
}

/// `/api/traffic?from=&to=`, unix seconds; a day to now by default.
pub(crate) fn traffic(path: &Path, query: &str) -> Result<Value> {
    let (from, to) = api::range(query)?;
    let to = to.unwrap_or_else(api::now);
    if from.is_some_and(|from| from > to) {
        return Err(api::refused_backward());
    }
    api::read_database(path, |reader| traffic_of(reader, from, to))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(second: i64, received: i64, sent: Option<i64>) -> ServerCounts {
        ServerCounts {
            at: second * 1_000_000_000,
            ntp_received: received,
            ntp_dropped: 0,
            ntp_authenticated: 0,
            ntp_interleaved: 0,
            nts_ke_accepted: 0,
            responses_sent: sent,
        }
    }

    #[test]
    fn spreads_a_difference_over_the_time_between_rows() {
        let grid = Grid::new(0.0, 7200.0);
        assert_eq!(grid.width, 60.0);
        // 600 requests over ten minutes, rows ten minutes apart.
        let got = served(
            &grid,
            &[row(0, 1000, Some(1000)), row(600, 1600, Some(1590))],
        );
        let received = got["received"].as_array().expect("rates");
        assert!((received[0].as_f64().expect("a rate") - 1.0).abs() < 1e-9);
        assert!((received[9].as_f64().expect("a rate") - 1.0).abs() < 1e-9);
        assert!(received[10].is_null());
        assert_eq!(got["totals"]["received"], json!(600.0));
        assert_eq!(got["totals"]["covered"], json!(600.0));
        assert_eq!(got["totals"]["sent"], json!(590.0));
        assert!((got["peak"]["rate"].as_f64().expect("a peak") - 1.0).abs() < 1e-9);
    }

    #[test]
    fn a_reset_is_not_traffic() {
        let grid = Grid::new(0.0, 3600.0);
        let got = served(
            &grid,
            &[
                row(0, 5000, None),
                row(60, 5060, None),
                row(120, 10, None),
                row(180, 70, None),
            ],
        );
        assert_eq!(got["totals"]["received"], json!(120.0));
        assert!(got["sent"].is_null());
        assert!(got["totals"]["sent"].is_null());
    }

    #[test]
    fn counts_only_what_falls_in_the_range() {
        let grid = Grid::new(3600.0, 7200.0);
        // An hour before the range and an hour in it, evenly.
        let got = served(&grid, &[row(0, 0, None), row(7200, 7200, None)]);
        assert_eq!(got["totals"]["received"], json!(3600.0));
    }

    #[test]
    fn upstream_requests_per_hour_by_source() {
        let grid = Grid::new(0.0, 3600.0);
        let t = |source_id, second: i64, total| Transmitted {
            source_id,
            at: second * 1_000_000_000,
            total,
        };
        let names = BTreeMap::from([(1, "ntp.example".to_owned())]);
        let got = upstream(
            &grid,
            &[t(1, 0, 10), t(1, 64, 11), t(1, 128, 12), t(2, 0, 3)],
            &names,
        );
        let sources = got.as_array().expect("sources");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0]["name"], json!("ntp.example"));
        assert_eq!(sources[0]["sent"], json!(2.0));
        let first = sources[0]["per_hour"][0].as_f64().expect("a rate");
        assert!((first - 3600.0 / 64.0).abs() < 1e-6);
    }
}
