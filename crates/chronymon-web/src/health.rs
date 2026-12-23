//! `/api/health`: the host's temperature, load, memory and traffic, and
//! the NTP Pool's score; and `/api/clients`: chronyd's client log as
//! counted.  Bucketed on [`Grid`]: a gauge by its mean, a counter, the
//! bytes sent and received, by its rate, as `/api/traffic` does.

use crate::viewer::masked;
use chronymon_log::reader::ApplianceRow;
use chronymon_log::reader::ApplianceSourceRow;
use chronymon_log::reader::PoolScoreRow;
use std::path::Path;

use anyhow::Result;
use chronymon_log::reader::ConstellationRow;
use chronymon_log::reader::HostHealthRow;
use chronymon_log::reader::Reader;
use chronymon_log::reader::SatelliteRow;
use chronymon_log::reader::SkyPoint;
use chronymon_log::reader::SyncState;
use serde_json::Value;
use serde_json::json;

use crate::api;
use crate::traffic::DEFAULT_RANGE;
use crate::traffic::Grid;
use crate::traffic::Series;
use crate::traffic::rates;
use crate::traffic::seconds;

/// The most pool scores or client counts sent as they are: past it,
/// every so many.
const MOST_POINTS: usize = 2000;

/// A gauge's mean in each bucket, null where none fell.
fn means(grid: &Grid, points: impl Iterator<Item = (f64, Option<f64>)>) -> Vec<Value> {
    let n = grid.len();
    let (mut sums, mut counts) = (vec![0.0; n], vec![0u32; n]);
    for (t, v) in points {
        if let (Some(i), Some(v)) = (grid.index(t), v) {
            sums[i] += v;
            counts[i] += 1;
        }
    }
    sums.iter()
        .zip(&counts)
        .map(|(s, c)| {
            if *c > 0 {
                json!(s / f64::from(*c))
            } else {
                Value::Null
            }
        })
        .collect()
}

/// Every so many of `rows`, so at most [`MOST_POINTS`], the newest kept.
fn thinned<T: Clone>(rows: &[T]) -> Vec<T> {
    thinned_to(rows, MOST_POINTS)
}

/// Every so many of `rows`, so at most `most`, the newest kept.
fn thinned_to<T: Clone>(rows: &[T], most: usize) -> Vec<T> {
    let every = rows.len().div_ceil(most.max(1)).max(1);
    let mut kept: Vec<T> = rows.iter().rev().step_by(every).cloned().collect();
    kept.reverse();
    kept
}

/// The range a request asks for: `from=` and `to=`, unix seconds, a
/// day to now by default.
fn range(query: &str) -> Result<(f64, f64)> {
    let (from, to) = api::range(query)?;
    let to = to.unwrap_or_else(api::now);
    let from = from
        .filter(|from| *from > 0.0)
        .unwrap_or(to - DEFAULT_RANGE);
    if from > to {
        return Err(api::refused_backward());
    }
    Ok((from, to))
}

/// Bytes per second received and sent, from consecutive rows; an
/// interval the counters went back in, a reboot, is left out.
fn traffic(grid: &Grid, rows: &[HostHealthRow]) -> (Vec<Value>, Vec<Value>) {
    let n = grid.len();
    let (mut rx, mut tx) = (Series::new(n), Series::new(n));
    for pair in rows.windows(2) {
        let (before, now) = (&pair[0], &pair[1]);
        if now.rx_bytes < before.rx_bytes || now.tx_bytes < before.tx_bytes {
            continue;
        }
        let (a, b) = (seconds(before.at), seconds(now.at));
        rx.add(grid, a, b, (now.rx_bytes - before.rx_bytes) as f64);
        tx.add(grid, a, b, (now.tx_bytes - before.tx_bytes) as f64);
    }
    (rates(&rx.sums, &rx.covered), rates(&tx.sums, &tx.covered))
}

/// The longest a tracking row's state is taken to last: a longer gap is
/// chronymond or chronyd down, unknown rather than good or bad.
const LONGEST_STATE: f64 = 300.0;

/// The shares of the known time from `from` to `to` that chronyd was
/// synchronized, and at stratum 1, from its tracking rows.
fn availability(rows: &[SyncState], from: f64, to: f64) -> Value {
    let (mut known, mut synchronized, mut stratum1) = (0.0, 0.0, 0.0);
    for pair in rows.windows(2) {
        let (a, b) = (seconds(pair[0].at).max(from), seconds(pair[1].at).min(to));
        let span = (b - a).min(LONGEST_STATE);
        if span <= 0.0 {
            continue;
        }
        known += span;
        if pair[0].synchronized {
            synchronized += span;
            if pair[0].stratum == 1 {
                stratum1 += span;
            }
        }
    }
    let share = |part: f64| (known > 0.0).then(|| part / known);
    json!({
        "known": known,
        "synchronized": share(synchronized),
        "stratum1": share(stratum1),
    })
}

fn health_of(reader: &Reader, from: f64, to: f64) -> Result<Value> {
    let grid = Grid::new(from, to);
    let rows = reader.host_health(grid.from, to)?;
    let at = |r: &HostHealthRow| seconds(r.at);
    let memory_used = |r: &HostHealthRow| match (r.memory_total, r.memory_available) {
        (Some(total), Some(available)) if total > 0 => Some(1.0 - available as f64 / total as f64),
        _ => None,
    };
    let (rx, tx) = traffic(&grid, &rows);
    let latest = reader.latest_host_health()?.map(|r| {
        json!({
            "at": at(&r),
            "cpu_temperature": r.cpu_temperature,
            "load": r.load,
            "memory_total": r.memory_total,
            "memory_available": r.memory_available,
            "memory_used": memory_used(&r),
        })
    });
    let size = reader.database_size()?;
    let scores = reader.pool_scores(from, to)?;
    let latest_scores = reader.latest_pool_scores()?;
    let monitors = reader.pool_monitors()?;
    // A pool entry for each address the NTP Pool knows the server by.
    let pools: Vec<Value> = reader
        .pool_addresses()?
        .into_iter()
        .map(|address| {
            let mine: Vec<&PoolScoreRow> = scores.iter().filter(|s| s.address == address).collect();
            let mine = thinned(&mine);
            json!({
                "address": address,
                "latest": latest_scores.iter().find(|s| s.address == address)
                    .map(|s| json!({ "at": seconds(s.at), "score": s.score })),
                "monitors": monitors.iter().filter(|m| m.address == address).map(|m| json!({
                    "name": m.name,
                    "type": m.kind,
                    "status": m.status,
                    "score": m.score,
                    "avg_rtt": m.avg_rtt,
                    "at": m.at.map(seconds),
                    "offset": m.offset,
                    "rtt": m.rtt,
                })).collect::<Vec<_>>(),
                "t": mine.iter().map(|s| seconds(s.at)).collect::<Vec<_>>(),
                "score": mine.iter().map(|s| s.score).collect::<Vec<_>>(),
            })
        })
        .collect();
    // The first, as one pool was given before several could be.
    let pool = pools.first().cloned().unwrap_or_else(
        || json!({ "address": null, "latest": null, "monitors": [], "t": [], "score": [] }),
    );
    Ok(json!({
        "from": from,
        "to": to,
        "width": grid.width,
        "t": grid.starts(),
        "cpu_temperature": means(&grid, rows.iter().map(|r| (at(r), r.cpu_temperature))),
        "load": means(&grid, rows.iter().map(|r| (at(r), Some(r.load[0])))),
        "memory_used": means(&grid, rows.iter().map(|r| (at(r), memory_used(r)))),
        "rx": rx,
        "tx": tx,
        "latest": latest,
        "pool": pool,
        "pools": pools,
        "availability": availability(&reader.sync_states(from, to)?, from, to),
        "database": {
            "bytes": size.bytes,
            "free_bytes": size.free_bytes,
            "oldest": size.oldest.map(seconds),
            "retention_days": reader.retention_days()?,
        },
    }))
}

/// `/api/health?from=&to=`.
pub(crate) fn health(path: &Path, query: &str) -> Result<Value> {
    let (from, to) = range(query)?;
    api::read_database(path, |reader| health_of(reader, from, to))
}

/// A fix in words: gpsd's TPV mode, and status 7, a timing receiver's
/// surveyed-in position.
fn fix_words(mode: i64, status: Option<i64>) -> &'static str {
    match (mode, status) {
        (_, Some(7)) => "time fix",
        (3, _) => "3D fix",
        (2, _) => "2D fix",
        (1, _) => "no fix",
        _ => "unknown",
    }
}

/// `/api/gnss?from=&to=`: each receiver's fix and satellites now, by
/// constellation, and its satellites and signal over the range.
pub(crate) fn gnss(path: &Path, query: &str) -> Result<Value> {
    let (from, to) = range(query)?;
    api::read_database(path, |reader| {
        let grid = Grid::new(from, to);
        let constellations = reader.latest_constellations()?;
        let receivers: Vec<Value> = reader
            .gnss_latest()?
            .into_iter()
            .map(|g| {
                let sky = reader.sky(&g.device, grid.from, to)?;
                let at = |p: &SkyPoint| seconds(p.at);
                let mine: Vec<Value> = constellations
                    .iter()
                    .filter(|c| c.device == g.device)
                    .map(|c| {
                        json!({
                            "name": c.name,
                            "seen": c.seen,
                            "used": c.used,
                            "snr_mean": c.snr_mean,
                            "snr_used_mean": c.snr_used_mean,
                        })
                    })
                    .collect();
                let snr_now = sky.last().and_then(|p| p.snr_used_mean);
                // The constellations' totals where they are listed: the
                // same SKY the table and the chart are of.
                let total = |count: fn(&ConstellationRow) -> i64, fallback: Option<i64>| {
                    if constellations.iter().any(|c| c.device == g.device) {
                        Some(
                            constellations
                                .iter()
                                .filter(|c| c.device == g.device)
                                .map(count)
                                .sum(),
                        )
                    } else {
                        fallback
                    }
                };
                Ok(json!({
                    "device": g.device,
                    "at": seconds(g.at),
                    "mode": g.mode,
                    "status": g.status,
                    "fix": fix_words(g.mode, g.status),
                    "used": total(|c| c.used, g.satellites_used),
                    "seen": total(|c| c.seen, g.satellites_seen),
                    "pdop": g.pdop,
                    "tdop": g.tdop,
                    "snr_used_mean": snr_now,
                    "constellations": mine,
                    "series": {
                        "used": means(&grid, sky.iter().map(|p| (at(p), Some(p.used as f64)))),
                        "seen": means(&grid, sky.iter().map(|p| (at(p), Some(p.seen as f64)))),
                        "snr": means(&grid, sky.iter().map(|p| (at(p), p.snr_used_mean))),
                    },
                }))
            })
            .collect::<Result<_>>()?;
        Ok(json!({
            "from": from,
            "to": to,
            "width": grid.width,
            "t": grid.starts(),
            "receivers": receivers,
        }))
    })
}

/// The most track points sent for the sky plot.
const MOST_TRACK_POINTS: usize = 8_000;

/// How long before a satellite's place now its earlier place is taken
/// from, seconds: far enough along its orbit to tell the orbit's plane.
const EARLIER: i64 = 600;

/// `/api/sky?from=&to=`: each receiver's satellites now, where they are,
/// where they were [`EARLIER`], and their signal; their tracks across
/// the sky over the range; and the receiver's place, in whole degrees.
pub(crate) fn sky(path: &Path, query: &str) -> Result<Value> {
    let (from, to) = range(query)?;
    api::read_database(path, |reader| {
        // The range, and back far enough for an earlier place.
        let rows = reader.satellites(from.min(to - EARLIER as f64 * 2.0), to)?;
        let mut devices: Vec<&str> = rows.iter().map(|r| r.device.as_str()).collect();
        devices.sort_unstable();
        devices.dedup();
        let receivers: Vec<Value> = devices
            .into_iter()
            .map(|device| {
                let mine: Vec<&SatelliteRow> = rows.iter().filter(|r| r.device == device).collect();
                let newest = mine.iter().map(|r| r.at).max().unwrap_or(0);
                let earlier_at = newest - EARLIER * 1_000_000_000;
                let earlier = |s: &SatelliteRow| {
                    mine.iter()
                        .filter(|r| {
                            r.constellation == s.constellation
                                && r.svid == s.svid
                                && r.at <= earlier_at
                                && r.azimuth.is_some()
                                && r.elevation.is_some()
                        })
                        .max_by_key(|r| r.at)
                        .map(|r| json!([r.azimuth, r.elevation]))
                };
                let now: Vec<Value> = mine
                    .iter()
                    .filter(|r| r.at == newest)
                    .map(|r| {
                        json!({
                            "constellation": r.constellation,
                            "svid": r.svid,
                            "azimuth": r.azimuth,
                            "elevation": r.elevation,
                            "snr": r.snr,
                            "used": r.used,
                            "earlier": earlier(r),
                        })
                    })
                    .collect();
                let from_stored = (from * 1e9) as i64;
                let placed: Vec<&&SatelliteRow> = mine
                    .iter()
                    .filter(|r| r.at >= from_stored && r.azimuth.is_some() && r.elevation.is_some())
                    .collect();
                let tracks: Vec<Value> = thinned_to(&placed, MOST_TRACK_POINTS)
                    .into_iter()
                    .map(|r| json!([r.azimuth, r.elevation, r.snr, r.constellation]))
                    .collect();
                json!({
                    "device": device,
                    "at": seconds(newest),
                    "satellites": now,
                    "tracks": tracks,
                })
            })
            .collect();
        let place = reader.receiver_place()?.map(|(lat, lon)| json!([lat, lon]));
        Ok(json!({ "from": from, "to": to, "place": place, "receivers": receivers }))
    })
}

/// The most points sent for one satellite's history.
const MOST_HISTORY_POINTS: usize = 2_000;

/// `/api/satellite?constellation=&svid=&from=&to=`: one satellite's
/// signal, elevation and use over the range, thinned to at most
/// [`MOST_HISTORY_POINTS`].
pub(crate) fn satellite(path: &Path, query: &str) -> Result<Value> {
    let (from, to) = range(query)?;
    let constellation = chronymon_http::value(query, "constellation").unwrap_or_default();
    let svid: i64 = chronymon_http::value(query, "svid")
        .and_then(|s| s.parse().ok())
        .unwrap_or(-1);
    api::read_database(path, |reader| {
        let rows = reader.satellite_history(&constellation, svid, from, to)?;
        let thinned = thinned_to(&rows, MOST_HISTORY_POINTS);
        Ok(json!({
            "from": from,
            "to": to,
            "constellation": constellation,
            "svid": svid,
            "t": thinned.iter().map(|r| seconds(r.at)).collect::<Vec<_>>(),
            "snr": thinned.iter().map(|r| r.snr).collect::<Vec<_>>(),
            "elevation": thinned.iter().map(|r| r.elevation).collect::<Vec<_>>(),
            "used": thinned.iter().map(|r| r.used).collect::<Vec<_>>(),
        }))
    })
}

/// A count as a chart's value.
#[expect(clippy::cast_precision_loss, reason = "small counts")]
fn counted(v: Option<i64>) -> Option<f64> {
    v.map(|v| v as f64)
}

/// The most points sent for each appliance's history.
const MOST_APPLIANCE_POINTS: usize = 1_500;

/// `/api/appliances?from=&to=`: the other NTP servers chronymond reads,
/// each with its newest read and its history over the range, thinned to
/// at most [`MOST_APPLIANCE_POINTS`].
pub(crate) fn appliances(path: &Path, query: &str) -> Result<Value> {
    let (from, to) = range(query)?;
    api::read_database(path, |reader| {
        let rows = reader.appliances(from, to)?;
        let appliances: Vec<Value> = reader
            .latest_appliances()?
            .into_iter()
            .map(|latest| {
                let mine: Vec<&ApplianceRow> =
                    rows.iter().filter(|r| r.name == latest.name).collect();
                let thinned = thinned_to(&mine, MOST_APPLIANCE_POINTS);
                let series = |f: fn(&ApplianceRow) -> Option<f64>| {
                    thinned.iter().map(|r| f(r)).collect::<Vec<_>>()
                };
                let mut appliance = appliance_json(&latest);
                appliance["series"] = json!({
                        "t": thinned.iter().map(|r| seconds(r.at)).collect::<Vec<_>>(),
                        "rx_rate": series(|r| r.rx_rate),
                        "tx_rate": series(|r| r.tx_rate),
                        "clients": series(|r| counted(r.clients)),
                        "sats_used": series(|r| counted(r.sats_used)),
                        "sats_seen": series(|r| counted(r.sats_seen)),
                        "snr_mean": series(|r| r.snr_mean),
                        "temperature": series(|r| r.temperature),
                        "board_temperature": series(|r| r.board_temperature),
                        "oscillator_temperature": series(|r| r.oscillator_temperature),
                        "clock_jitter": series(|r| r.clock_jitter),
                        "system_jitter": series(|r| r.system_jitter),
                        "pll_frequency": series(|r| r.pll_frequency),
                        "discipline": series(|r| r.discipline),
                        "pps_gps_stddev": series(|r| r.pps_gps_stddev),
                        "pps_in_offset": series(|r| r.pps_in_offset),
                        "pps_out_offset": series(|r| r.pps_out_offset),
                        "pps_hold_offset": series(|r| r.pps_hold_offset),
                        "stratum": series(|r| counted(r.stratum)),
                        "cpu": series(|r| r.cpu),
                        "memory_used": series(|r| r.memory_used),
                });
                appliance
            })
            .collect();
        Ok(json!({ "from": from, "to": to, "appliances": appliances }))
    })
}

/// The most points a line of `/api/appliance_sources` has: a source
/// read every minute has a day's.
const MOST_SOURCE_POINTS: usize = 1440;

/// `/api/appliance_sources?from=&to=`: the watched appliance's NTP
/// sources as last read, and each one's delay, offset and jitter over
/// the range, a line a remote, in the table's order.
pub(crate) fn appliance_sources(path: &Path, query: &str) -> Result<Value> {
    let (from, to) = range(query)?;
    api::read_database(path, |reader| {
        let Some(name) = reader.watched_appliance()? else {
            return Ok(
                json!({ "from": from, "to": to, "name": null, "at": null, "latest": [], "lines": [] }),
            );
        };
        let latest = reader.latest_appliance_sources(&name)?;
        // The names its sources are shown by, the rest by their address.
        let names = reader.source_names()?;
        let label = |remote: &str| {
            names
                .iter()
                .find(|(address, _)| address == remote)
                .map_or_else(|| remote.to_owned(), |(_, n)| n.clone())
        };
        let rows: Vec<ApplianceSourceRow> = reader
            .appliance_sources(from, to)?
            .into_iter()
            .filter(|r| r.name == name)
            .collect();
        // The table's remotes first, in its order, then any gone since.
        let mut remotes: Vec<&str> = latest.iter().map(|s| s.remote.as_str()).collect();
        for r in &rows {
            if !remotes.contains(&r.remote.as_str()) {
                remotes.push(&r.remote);
            }
        }
        let lines: Vec<Value> = remotes
            .iter()
            .map(|remote| {
                let mine: Vec<&ApplianceSourceRow> =
                    rows.iter().filter(|r| r.remote == *remote).collect();
                let thinned = thinned_to(&mine, MOST_SOURCE_POINTS);
                let series = |f: fn(&ApplianceSourceRow) -> Option<f64>| {
                    thinned.iter().map(|r| f(r)).collect::<Vec<_>>()
                };
                json!({
                    "remote": remote,
                    "label": label(remote),
                    "kind": mine.last().and_then(|r| r.kind.clone()),
                    "t": thinned.iter().map(|r| seconds(r.at)).collect::<Vec<_>>(),
                    "delay": series(|r| r.delay),
                    "offset": series(|r| r.offset),
                    "jitter": series(|r| r.jitter),
                })
            })
            .collect();
        let source = |s: &ApplianceSourceRow| {
            json!({
                "tally": s.tally,
                "remote": s.remote,
                "label": label(&s.remote),
                "refid": s.refid,
                "stratum": s.stratum,
                "kind": s.kind,
                "since": s.since,
                "poll": s.poll,
                "reach": s.reach,
                "delay": s.delay,
                "offset": s.offset,
                "jitter": s.jitter,
            })
        };
        Ok(json!({
            "from": from,
            "to": to,
            "name": name,
            "at": latest.first().map(|s| seconds(s.at)),
            "latest": latest.iter().map(source).collect::<Vec<_>>(),
            "lines": lines,
        }))
    })
}

/// An appliance's read as JSON: what `/api/appliances` and, for an
/// appliance watched alone, `/api/status` give of it.
pub(crate) fn appliance_json(latest: &ApplianceRow) -> Value {
    json!({
        "name": latest.name,
        "at": seconds(latest.at),
        "error": latest.error,
        "model": latest.model,
        "version": latest.version,
        "uptime": latest.uptime,
        "status": latest.status,
        "stratum": latest.stratum,
        "leap": latest.leap,
        "clock_jitter": latest.clock_jitter,
        "system_jitter": latest.system_jitter,
        "pll_frequency": latest.pll_frequency,
        "rx_rate": latest.rx_rate,
        "tx_rate": latest.tx_rate,
        "clients": latest.clients,
        "clients_v4": latest.clients_v4,
        "clients_v6": latest.clients_v6,
        "gnss_mode": latest.gnss_mode,
        "sats_seen": latest.sats_seen,
        "sats_used": latest.sats_used,
        "snr_mean": latest.snr_mean,
        "temperature": latest.temperature,
        "board_temperature": latest.board_temperature,
        "oscillator_temperature": latest.oscillator_temperature,
        "power": latest.power,
        "power_status": latest.power_status,
        "cpu": latest.cpu,
        "memory_used": latest.memory_used,
        "memory_total": latest.memory_total,
        "discipline": latest.discipline,
        "pps_gps_stddev": latest.pps_gps_stddev,
        "pps_in_offset": latest.pps_in_offset,
        "pps_out_offset": latest.pps_out_offset,
        "pps_hold_offset": latest.pps_hold_offset,
        "pps_gps_frequency": latest.pps_gps_frequency,
        "pps_out_frequency": latest.pps_out_frequency,
        "ptp_state": latest.ptp_state,
    })
}

/// The sky mask's cells, degrees on a side.
const SKY_CELL: f64 = 10.0;

/// `/api/skymask?from=&to=`: the satellites' mean signal over the range
/// by where in the sky, in cells of [`SKY_CELL`] degrees, each with its
/// readings and those that heard nothing.
pub(crate) fn sky_mask(path: &Path, query: &str) -> Result<Value> {
    let (from, to) = range(query)?;
    api::read_database(path, |reader| {
        let cells: Vec<Value> = reader
            .sky_mask(from, to, SKY_CELL)?
            .into_iter()
            .map(|c| json!([c.azimuth, c.elevation, c.snr_mean, c.readings, c.unheard]))
            .collect();
        Ok(json!({ "from": from, "to": to, "cell": SKY_CELL, "cells": cells }))
    })
}

/// `/api/clients?from=&to=`: chronyd's clients counted over the range,
/// the busiest, and the internet's by country as last counted; for the
/// public view, the busiest from the internet alone, their addresses
/// masked.
pub(crate) fn clients(path: &Path, query: &str, public: bool) -> Result<Value> {
    let (from, to) = range(query)?;
    api::read_database(path, |reader| {
        let counts = thinned(&reader.client_counts(from, to)?);
        let latest = reader.latest_client_counts()?.map(|c| {
            json!({
                "at": seconds(c.at),
                "clients": c.clients,
                "ipv4": c.ipv4,
                "ipv6": c.ipv6,
                "active": c.active,
                "window": c.window,
                "local": c.local,
                "local_active": c.local_active,
            })
        });
        let top: Vec<Value> = reader
            .top_clients()?
            .into_iter()
            .filter(|c| !(public && c.local))
            .map(|c| {
                json!({
                    "address": if public { masked(&c.address) } else { c.address },
                    "ntp_hits": c.ntp_hits,
                    "ntp_drops": c.ntp_drops,
                    "interval": c.interval,
                    "last_ago": c.last_ago,
                    "local": c.local,
                    "at": seconds(c.at),
                })
            })
            .collect();
        let countries: Vec<Value> = reader
            .client_countries()?
            .into_iter()
            .map(|c| json!({ "country": c.country, "clients": c.clients, "active": c.active, "at": seconds(c.at) }))
            .collect();
        Ok(json!({
            "from": from,
            "to": to,
            "countries": countries,
            "countries_source": reader.geoip_database()?,
            "t": counts.iter().map(|c| seconds(c.at)).collect::<Vec<_>>(),
            "clients": counts.iter().map(|c| c.clients).collect::<Vec<_>>(),
            "active": counts.iter().map(|c| c.active).collect::<Vec<_>>(),
            "local_active": counts.iter().map(|c| c.local_active).collect::<Vec<_>>(),
            "ipv4": counts.iter().map(|c| c.ipv4).collect::<Vec<_>>(),
            "ipv6": counts.iter().map(|c| c.ipv6).collect::<Vec<_>>(),
            "latest": latest,
            "top": top,
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(second: i64, rx: i64, temperature: f64) -> HostHealthRow {
        HostHealthRow {
            at: second * 1_000_000_000,
            cpu_temperature: Some(temperature),
            load: [0.5, 0.4, 0.3],
            memory_total: Some(1000),
            memory_available: Some(250),
            rx_bytes: rx,
            tx_bytes: rx / 2,
        }
    }

    #[test]
    fn gauges_by_mean_and_traffic_by_rate() {
        let grid = Grid::new(0.0, 3600.0);
        let rows = [row(0, 0, 50.0), row(30, 6000, 52.0), row(60, 12_000, 54.0)];
        let temperatures = means(
            &grid,
            rows.iter().map(|r| (seconds(r.at), r.cpu_temperature)),
        );
        // 0 and 30 s in the first minute's bucket, 60 s in the second.
        assert_eq!(temperatures[0], json!(51.0));
        assert_eq!(temperatures[1], json!(54.0));
        let (rx, tx) = traffic(&grid, &rows);
        assert_eq!(rx[0], json!(200.0));
        assert_eq!(tx[0], json!(100.0));
        // A reboot, the counters back to near 0: not traffic.
        let (rx, _) = traffic(&grid, &[row(0, 9000, 50.0), row(60, 10, 50.0)]);
        assert!(rx[0].is_null());
    }

    #[test]
    fn availability_over_the_known_time() {
        let state = |second: i64, stratum: i64, synchronized: bool| SyncState {
            at: second * 1_000_000_000,
            stratum,
            synchronized,
        };
        // 100 s at stratum 1, 100 s at 2, then an hour's gap counted as
        // LONGEST_STATE at most.
        let rows = [
            state(0, 1, true),
            state(100, 2, true),
            state(200, 1, false),
            state(3800, 1, true),
        ];
        let got = availability(&rows, 0.0, 4000.0);
        assert_eq!(got["known"], json!(500.0));
        assert_eq!(got["synchronized"], json!(0.4));
        assert_eq!(got["stratum1"], json!(0.2));
    }

    #[test]
    fn thins_to_at_most_the_points_sent_keeping_the_newest() {
        let rows: Vec<usize> = (0..5000).collect();
        let kept = thinned(&rows);
        assert!(kept.len() <= MOST_POINTS);
        assert_eq!(kept.last(), Some(&4999));
    }
}
