//! The JSON the pages read, from the database.
//!
//! Times are unix seconds, as numbers, which is what a chart's time axis
//! takes.  Requests name tables and columns by the reader's own names
//! and are checked against its lists, and against what one answer may
//! cost, before the database is opened: a request that fails either is
//! [`Refused`].

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::Path;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::bail;
use chronymon_log::reader::Column;
use chronymon_log::reader::Key;
use chronymon_log::reader::MAX_POINTS;
use chronymon_log::reader::MIN_POINTS;
use chronymon_log::reader::Reader;
use chronymon_log::reader::Source;
use chronymon_log::reader::Table;
use chronymon_log::reader::Values;
use chronymon_log::reader::Window;
use jiff::Timestamp;
use serde_json::Value;
use serde_json::json;

use crate::tempcomp;
use crate::tempcomp::Unfitted;

/// The strip's name for chronyd's reference while it serves its local
/// reference, whose address is unspecified.
const LOCAL_REFERENCE: &str = "local reference";

/// The window shown when a request names none, in seconds: the last
/// hour of what the table holds.
const DEFAULT_WINDOW: f64 = 3600.0;
/// Buckets when a request names no number.
const DEFAULT_POINTS: usize = 1500;
/// The most buckets of all its columns together one history answers:
/// the Live page's every column and its log's, at the most points, with
/// room to spare.  Each is three numbers, so a request for a column many
/// times over could otherwise cost hundreds of megabytes.
const MAX_CELLS: usize = 16 * MAX_POINTS;
/// The most events one request may ask for, and how many when it names
/// no number.
const MAX_EVENTS: usize = 5000;
const DEFAULT_EVENTS: usize = 500;
/// The most readings a distribution is drawn from: some weeks of a
/// once-a-second clock, which a sort handles in well under a second.
const MAX_VALUES: usize = 2_000_000;
/// The percentiles a distribution reports.
const PERCENTILES: [f64; 9] = [0.1, 1.0, 5.0, 25.0, 50.0, 75.0, 95.0, 99.0, 99.9];
/// The histogram's bins, and the percentiles its ends are at: the rest
/// is counted as below or above, so one outlier does not squeeze the
/// whole distribution into a bin.
const BINS: usize = 60;
const HISTOGRAM_FROM: f64 = 0.5;
const HISTOGRAM_TO: f64 = 99.5;

/// Nanoseconds in a second.
const NANOSECONDS: f64 = 1e9;

/// The kernel's name for this host, which is chronyd's: the web view
/// runs beside the daemon it reads (one host, PLAN.md).
const HOSTNAME: &str = "/proc/sys/kernel/hostname";

/// This host's name, for the pages to say whose clock they show; None
/// where the kernel will not say.
fn host() -> Option<String> {
    let name = fs::read_to_string(HOSTNAME).ok()?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// A request this does not answer: a name it does not serve, a value
/// that does not parse, or more than one answer may cost.  Answered 400,
/// where a database that cannot answer is the server's failure.
#[derive(Debug)]
pub(crate) struct Refused(String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// A request refused, for `why`.
fn refused(why: String) -> anyhow::Error {
    Refused(why).into()
}

/// `f` of the database at `path`, open to read (`Reader::read`), or
/// why not: a database that is not there yet is the daemon not having
/// run, which the pages say.
fn read<T>(path: &Path, f: impl Fn(&Reader) -> Result<T>) -> Result<T> {
    if !path.exists() {
        bail!(
            "no database at {} yet: chronymond has not run, or writes elsewhere",
            path.display()
        );
    }
    Reader::read(path, f)
}

/// Unix nanoseconds, as stored, as seconds.
fn seconds(stored: i64) -> f64 {
    stored as f64 / NANOSECONDS
}

pub(crate) fn now() -> f64 {
    let ms = Timestamp::now().as_millisecond() as f64;
    ms / 1e3
}

/// Columns as an object, by name.
fn object(values: &Values) -> Value {
    Value::Object(
        values
            .iter()
            .map(|(k, v)| ((*k).to_owned(), json!(v)))
            .collect(),
    )
}

/// One query parameter.
fn value(query: &str, key: &str) -> Option<String> {
    chronymon_http::value(query, key)
}

/// A number a request gives, if it gives one.
fn number(query: &str, key: &str) -> Result<Option<f64>> {
    value(query, key)
        .map(|v| {
            v.parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .ok_or_else(|| refused(format!("{key}={v} is not a number")))
        })
        .transpose()
}

/// A count a request gives, if it gives one, at most `most`.
fn count(query: &str, key: &str, most: usize) -> Result<Option<usize>> {
    value(query, key)
        .map(|v| match v.parse::<usize>() {
            Ok(n) if n <= most => Ok(n),
            Ok(_) => Err(refused(format!("{key}={v} is more than {most}"))),
            Err(_) => Err(refused(format!("{key}={v} is not a count"))),
        })
        .transpose()
}

/// The table named `name`.
fn named(name: &str) -> Result<Table> {
    Table::from_name(name).ok_or_else(|| refused(format!("{name} is not a table this serves")))
}

/// The table a request names, `tracking` by default.
fn table(query: &str) -> Result<Table> {
    value(query, "table").map_or(Ok(Table::Tracking), |name| named(&name))
}

fn column(table: Table, name: &str) -> Result<Column> {
    table.column(name).ok_or_else(|| {
        refused(format!(
            "{name} is not a column of {} this serves; it has {}",
            table.name(),
            table.columns().join(", ")
        ))
    })
}

/// The one column of `table` a request names, `column=`.
fn one_column(query: &str, table: Table) -> Result<Column> {
    let name =
        value(query, "column").ok_or_else(|| refused("which column? no column=".to_owned()))?;
    column(table, &name)
}

/// The columns of `table` a request lists in `key`, each once.
fn columns(query: &str, key: &str, table: Table) -> Result<Vec<Column>> {
    let listed = value(query, key).ok_or_else(|| refused(format!("which columns? no {key}=")))?;
    let columns = listed
        .split(',')
        .filter(|c| !c.is_empty())
        .map(|c| column(table, c))
        .collect::<Result<Vec<_>>>()?;
    if columns.is_empty() {
        return Err(refused(format!("no columns in {key}=")));
    }
    if let Some(twice) = columns
        .iter()
        .enumerate()
        .find_map(|(n, c)| columns[..n].contains(c).then_some(c))
    {
        return Err(refused(format!("{} is in {key}= twice", twice.name())));
    }
    Ok(columns)
}

/// The buckets a request asks for, `points=`, as the reader will give
/// them.
fn points(query: &str) -> Result<usize> {
    Ok(count(query, "points", MAX_POINTS)?
        .unwrap_or(DEFAULT_POINTS)
        .max(MIN_POINTS))
}

/// The source a request names: the daemon's ID for a table keyed by
/// it, the log's name for a log's.
fn source(query: &str, table: Table) -> Result<Option<Key>> {
    value(query, "source")
        .map(|v| {
            if table.by_id() {
                v.parse::<i64>()
                    .map(Key::Id)
                    .with_context(|| format!("{v} is not a source ID"))
            } else {
                Ok(Key::Name(v))
            }
        })
        .transpose()
        .map_err(|e| refused(format!("{e:#}")))
}

/// The window a request names, or the last hour `table` holds, and the
/// table's extent, which the page needs for `all`.
fn window(reader: &Reader, tables: &[Table], asked: Asked) -> Result<(Window, Value)> {
    // The tables' extents together: a filled series spans both.
    let extent = tables
        .iter()
        .try_fold(None, |held: Option<(f64, f64)>, table| {
            Ok::<_, anyhow::Error>(match (held, reader.extent(*table)?) {
                (Some((a, b)), Some((c, d))) => Some((a.min(c), b.max(d))),
                (one, other) => one.or(other),
            })
        })?;
    let to = asked
        .to
        .unwrap_or_else(|| extent.map_or_else(now, |(_, last)| last));
    let from = asked.from.unwrap_or(to - DEFAULT_WINDOW);
    if from > to {
        return Err(refused(BACKWARD.to_owned()));
    }
    let (first, last) = extent.map_or((None, None), |(first, last)| (Some(first), Some(last)));
    Ok((
        Window {
            from,
            to,
            points: asked.points,
        },
        json!({ "from": from, "to": to, "first": first, "last": last }),
    ))
}

/// The range and buckets a request asks for, checked before the
/// database is opened; an end it leaves open is the window's to fill.
#[derive(Debug, Clone, Copy)]
struct Asked {
    /// `from=`, unix seconds.
    from: Option<f64>,
    /// `to=`, unix seconds.
    to: Option<f64>,
    /// `points=`, as [`points`] gives it.
    points: usize,
}

/// What `query` asks for, bucketed into `points`.
fn asked(query: &str, points: usize) -> Result<Asked> {
    let (from, to) = (number(query, "from")?, number(query, "to")?);
    if let (Some(from), Some(to)) = (from, to)
        && from > to
    {
        return Err(refused(BACKWARD.to_owned()));
    }
    Ok(Asked { from, to, points })
}

/// Why a range is refused whose end is before its start.
const BACKWARD: &str = "the range ends before it starts";

/// A refusal of a range that ends before it starts.
pub(crate) fn refused_backward() -> anyhow::Error {
    refused(BACKWARD.to_owned())
}

/// `from=` and `to=`, unix seconds, as a request gives them.
pub(crate) fn range(query: &str) -> Result<(Option<f64>, Option<f64>)> {
    Ok((number(query, "from")?, number(query, "to")?))
}

/// [`read`], for the other modules' answers.
/// The appliance the database at `path` watches alone, if any: none
/// for one that does not, or that cannot be read.
pub(crate) fn watched(path: &Path) -> Option<String> {
    read(path, |reader| Ok(reader.watched_appliance()?))
        .ok()
        .flatten()
}

pub(crate) fn read_database<T>(path: &Path, f: impl Fn(&Reader) -> Result<T>) -> Result<T> {
    read(path, f)
}

/// Add `bounds`' fields to `value`, an object.
fn with(mut value: Value, bounds: Value) -> Value {
    if let (Some(fields), Value::Object(extra)) = (value.as_object_mut(), bounds) {
        fields.extend(extra);
    }
    value
}

/// Each source's name to show: its configured name, else its address.
fn names(reader: &Reader) -> Result<HashMap<i64, String>> {
    Ok(reader
        .sources()?
        .into_iter()
        .map(|s| (s.id, s.name.filter(|n| !n.is_empty()).unwrap_or(s.address)))
        .collect())
}

/// The selected source's `reachability`, from its report: chronyd's
/// last 8 polls of it, a bit each, set if it answered.
const REACHABILITY: &str = "reachability";

/// Whether chronyd's selected source, as `sources` last say, has
/// answered none of its last 8 polls: chronyd keeps it selected, and
/// the clock unsteered, until it is stale beside the sources still
/// answering (4.8 `sources.c` `SRC_SelectSource`), which can be hours.
/// A source missing a few polls is ordinary loss, not this.
fn selected_unreachable(sources: &[Source]) -> bool {
    sources.iter().any(|s| {
        s.report.as_ref().is_some_and(|(state, values)| {
            state == "selected"
                && values
                    .iter()
                    .any(|(name, value)| *name == REACHABILITY && *value == 0.0)
        })
    })
}

/// Whether chronyd is synchronized to other than its own refclocks, as
/// `sources` last say: a refclock of its own is there and no refclock
/// is selected.  A refclock in `paired`, by address, another is locked
/// to, an NMEA a PPS numbers its pulses by, is the PPS's partner rather
/// than a clock of its own: alone, it does not make NTP a backup.  But
/// selected, it is the host's clock all the same: gpsd's PPS over SHM,
/// a kernel PPS locked to it beside it as `noselect`.
pub(crate) fn on_backups(sources: &[Source], paired: &[String]) -> bool {
    let refclocks = || {
        sources
            .iter()
            .filter(|s| !s.removed && s.mode == "refclock")
    };
    refclocks().any(|s| !paired.contains(&s.address))
        && !refclocks().any(|s| {
            s.report
                .as_ref()
                .is_some_and(|(state, _)| state == "selected")
        })
}

/// About how many of each `/api/tempcomp` gives at most, a longer range
/// every so many: temperatures, a few weeks of a 15 s sensor's; and
/// clock updates, a few weeks of a PPS's.  The fit reads them all and
/// gives about as many pairs as updates, for the scatter.
const TEMPCOMP_TEMPERATURES: usize = 100_000;
const TEMPCOMP_UPDATES: usize = 20_000;
/// Seconds after chronyd starts its frequency estimate is taken to be
/// settling: rough for a few minutes, longer without a drift file.
/// Fitted all the same, and said.
const TEMPCOMP_SETTLING: f64 = 3600.0;

/// `/api/tempcomp`: tempcomp.log's rows and chronyd's clock updates
/// over the range, row by row, each update with the clock's own
/// frequency and whether a PPS steered it, for the Temperature page's
/// fit.
pub(crate) fn tempcomp(path: &Path, query: &str) -> Result<Value> {
    let asked = asked(query, MIN_POINTS)?;
    read(path, |reader| {
        let (window, bounds) = window(reader, &[Table::TempcompSample], asked)?;
        let read = reader.tempcomp_readings(
            window.from,
            window.to,
            TEMPCOMP_TEMPERATURES,
            TEMPCOMP_UPDATES,
        )?;
        let (temperature, updates) = (&read.temperature, &read.updates);
        Ok(with(
            json!({
                "temperature": {
                    "at": temperature.rows.iter().map(|r| r.at).collect::<Vec<_>>(),
                    "temperature": temperature.rows.iter().map(|r| r.temperature).collect::<Vec<_>>(),
                    "stride": temperature.stride,
                },
                "updates": {
                    "at": updates.rows.iter().map(|r| r.at).collect::<Vec<_>>(),
                    "frequency": updates.rows.iter().map(|r| r.frequency).collect::<Vec<_>>(),
                    "pps": updates.rows.iter().map(|r| r.pps).collect::<Vec<_>>(),
                    "stride": updates.stride,
                },
            }),
            bounds,
        ))
    })
}

/// `/api/tempcomp/fit`: the Temperature page's fit of the range,
/// `/api/tempcomp`'s readings since the sensor last changed, every one:
/// the linear and quadratic fits, and the pairs fitted, every so many.
pub(crate) fn tempcomp_fit(path: &Path, query: &str) -> Result<Value> {
    let asked = asked(query, MIN_POINTS)?;
    let (read, since, starts, bounds) = read(path, |reader| {
        let (window, bounds) = window(reader, &[Table::TempcompSample], asked)?;
        let read = reader.tempcomp_readings(window.from, window.to, usize::MAX, usize::MAX)?;
        let starts = reader.chronyd_starts(window.from - TEMPCOMP_SETTLING, window.to)?;
        Ok((read, reader.tempcomp_since()?.map(seconds), starts, bounds))
    })?;
    // Fitted only since the sensor's readings start: before, another
    // sensor's, or not known.
    let rows = &read.temperature.rows;
    let first = since.map_or(0, |since| rows.partition_point(|r| r.at < since));
    let at: Vec<f64> = rows[first..].iter().map(|r| r.at).collect();
    let temperature: Vec<f64> = rows[first..].iter().map(|r| r.temperature).collect();
    let starts: Vec<f64> = starts.into_iter().map(seconds).collect();
    let mut drawn = 1;
    let fitted = tempcomp::scatter(&at, &temperature, &read.updates.rows).map(|s| {
        // Updates in chronyd's first hour, its estimate still settling.
        let settling = s
            .pairs
            .iter()
            .filter(|p| {
                let k = starts.partition_point(|start| *start <= p.at);
                k > 0 && p.at - starts[k - 1] < TEMPCOMP_SETTLING
            })
            .count();
        drawn = s.pairs.len().div_ceil(TEMPCOMP_UPDATES);
        let pairs = || s.pairs.iter().step_by(drawn);
        json!({
            "count": s.pairs.len(),
            "pairs": {
                "at": pairs().map(|p| p.at).collect::<Vec<_>>(),
                "x": pairs().map(|p| p.x).collect::<Vec<_>>(),
                "y": pairs().map(|p| p.y).collect::<Vec<_>>(),
            },
            "t0": s.t0,
            "spread": s.spread,
            "fits": s.fits.iter().map(|f| json!({
                "degree": f.degree,
                "c": f.c,
                "left": f.left,
                "determined": f.determined,
            })).collect::<Vec<_>>(),
            "unfitted": s.unfitted.iter().map(|(degree, why)| match why {
                Unfitted::Narrow(filled) => json!({
                    "degree": degree,
                    "why": "narrow",
                    "filled": filled,
                    "of": tempcomp::SPREAD_STRETCHES,
                }),
                Unfitted::Singular => json!({ "degree": degree, "why": "singular" }),
            }).collect::<Vec<_>>(),
            "settling": settling,
        })
    });
    Ok(with(
        json!({
            // Where the readings start, if any in the range are left out
            // before it.
            "since": since.filter(|_| first > 0),
            // The pairs given, every so many of those fitted.
            "stride": drawn,
            "fitted": fitted,
        }),
        bounds,
    ))
}

/// How old the daemon's last poll may be, in seconds, before the feed
/// is stale, at the least: a few missed polls are a busy host, more are
/// a daemon that has stopped.
const STALE_AFTER: f64 = 10.0;

/// How many of the daemon's polls may be missed, at the least, before
/// the feed is stale: a daemon polling less often than every
/// [`STALE_AFTER`] seconds is not stale between its polls.
const STALE_POLLS: f64 = 2.0;

/// How old the daemon's last poll may be, in seconds, before the feed is
/// stale, for a daemon polling every `poll_interval` seconds and
/// committing every `commit_interval`: the polls between commits are
/// seen only at the next.
pub(crate) fn stale_after(poll_interval: Option<f64>, commit_interval: Option<f64>) -> f64 {
    let poll = poll_interval.unwrap_or(0.0);
    let unseen = commit_interval.map_or(0.0, |commit| (commit - poll).max(0.0));
    STALE_AFTER.max(STALE_POLLS * poll) + unseen
}

/// `/api/status`: the daemon's last poll and the newest clock update,
/// with the reference's name.
pub(crate) fn status(path: &Path) -> Result<Value> {
    read(path, |reader| {
        let now = now();
        let status = reader.status()?.map(|s| {
            json!({
                "polled_at": seconds(s.polled_at),
                "age": now - seconds(s.polled_at),
                "state": s.state,
                "detail": s.detail,
                "chronyd_pid": s.chronyd_pid,
            })
        });
        let tracking = reader.latest_tracking()?;
        let sources = reader.sources()?;
        // An appliance watched alone, in place of chronyd: its last read.
        let watched = reader.watched_appliance()?;
        let appliance = match &watched {
            Some(name) => reader
                .latest_appliances()?
                .iter()
                .find(|a| &a.name == name)
                .map(crate::health::appliance_json),
            None => None,
        };
        // A refclock's address is its reference ID among the sources, but
        // tracking leaves it unspecified (chrony 4.6.1 `reference.c:959`).
        let reference_name = match &tracking {
            Some(t) if t.local() => Some(LOCAL_REFERENCE.to_owned()),
            Some(t) => {
                let reference_id = format!("{:08X}", t.reference_id);
                sources
                    .iter()
                    .find(|s| s.address == t.reference_address || s.address == reference_id)
                    .and_then(|s| s.name.clone())
            }
            None => None,
        };
        let paired: Vec<String> = reader
            .refclock_locks()?
            .iter()
            .map(|lock| lock.locked_to.to_string())
            .collect();
        let tracking = tracking.map(|t| {
            json!({
                // None while unsynchronized, which chronyd reports as 0.
                "reference_time": (t.reference_time != 0).then(|| seconds(t.reference_time)),
                "reference_id": format!("{:08X}", t.reference_id),
                "reference_address": t.reference_address,
                "stratum": t.stratum,
                "leap": t.leap,
                "values": object(&t.values),
            })
        });
        Ok(json!({
            "now": now,
            "host": watched.clone().or_else(host),
            "watched": watched,
            "appliance": appliance,
            "status": status,
            "stale_after": stale_after(reader.poll_interval()?, reader.commit_interval()?),
            "tracking": tracking,
            "reference_name": reference_name,
            "on_backups": on_backups(&sources, &paired),
            "selected_unreachable": selected_unreachable(&sources),
            "last_event": reader.latest_event_at()?.map(seconds),
            "tempcomp": match reader.tempcomp()? {
                Some(t) => json!({
                    "sensor": t.sensor,
                    "interval": t.interval,
                    "since": reader.tempcomp_since()?.map(seconds),
                }),
                None => Value::Null,
            },
            "chrony_config_error": reader.chrony_config_error()?,
            "troubles": reader
                .troubles()?
                .into_iter()
                .map(|t| json!({ "kind": t.kind.name(), "owner": t.owner }))
                .collect::<Vec<_>>(),
        }))
    })
}

/// The table and columns a request fills from, `fill=` and
/// `fill_columns=`, if it names one.
fn fill(query: &str) -> Result<Option<(Table, Vec<Column>)>> {
    value(query, "fill")
        .map(|name| {
            let fill = named(&name)?;
            Ok((fill, columns(query, "fill_columns", fill)?))
        })
        .transpose()
}

/// `/api/keys?table=`: the sources a log table names, by name, with
/// the span of their rows.
pub(crate) fn keys(path: &Path, query: &str) -> Result<Value> {
    let table = table(query)?;
    read(path, |reader| {
        Ok(Value::Array(
            reader
                .keys(table)?
                .into_iter()
                .map(|n| json!({ "name": n.name, "first": n.first, "last": n.last }))
                .collect(),
        ))
    })
}

/// `/api/history?table=&columns=a,b&from=&to=&points=&source=`: one
/// table's columns, bucketed on one grid, each with the indexes its
/// line breaks at, and the rows bucketed; with `fill=&fill_columns=`, a log's where the daemon
/// was not recording.  `unsynchronized` and `local`: `[from, to]`
/// pairs, for `tracking` when chronyd was unsynchronized and on its
/// local reference, else none.
pub(crate) fn history(path: &Path, query: &str) -> Result<Value> {
    let table = table(query)?;
    let columns = columns(query, "columns", table)?;
    let fill = fill(query)?;
    let source = source(query, table)?;
    let points = points(query)?;
    let cells = (columns.len() + fill.as_ref().map_or(0, |(_, c)| c.len())) * points;
    if cells > MAX_CELLS {
        return Err(refused(format!(
            "{cells} buckets, its columns at points={points}, is more than {MAX_CELLS}"
        )));
    }
    let asked = asked(query, points)?;
    read(path, |reader| {
        let tables: Vec<Table> = [Some(table), fill.as_ref().map(|f| f.0)]
            .into_iter()
            .flatten()
            .collect();
        let (window, bounds) = window(reader, &tables, asked)?;
        let series = match &fill {
            Some((fill, fill_columns)) => {
                reader.filled(table, &columns, *fill, fill_columns, window)?
            }
            None => reader.series(table, source.as_ref(), &columns, window)?,
        };
        let plots: Vec<Value> = series
            .plots
            .iter()
            .map(|p| {
                json!({
                    "table": p.table,
                    "column": p.column,
                    "mean": p.mean,
                    "min": p.min,
                    "max": p.max,
                    "gaps": p.gaps,
                })
            })
            .collect();
        // Where the clock's lines break for chronyd not synchronized to
        // a source, for the charts to mark.
        let not_synchronized = if table == Table::Tracking {
            Some(reader.not_synchronized(window)?)
        } else {
            None
        };
        let (unsynchronized, local) = not_synchronized
            .map(|n| (n.unsynchronized, n.local))
            .unwrap_or_default();
        Ok(with(
            json!({
                "at": series.at,
                "plots": plots,
                "rows": series.rows,
                "unsynchronized": unsynchronized,
                "local": local,
            }),
            bounds,
        ))
    })
}

/// `/api/overlay?table=&column=&from=&to=&points=`: one column of every
/// source, a line each, on one grid.
pub(crate) fn overlay(path: &Path, query: &str) -> Result<Value> {
    let table = table(query)?;
    if !table.by_id() {
        return Err(refused(format!(
            "{} is not a table of the daemon's sources",
            table.name()
        )));
    }
    let column = one_column(query, table)?;
    let asked = asked(query, points(query)?)?;
    read(path, |reader| {
        let (window, bounds) = window(reader, &[table], asked)?;
        let overlay = reader.overlay(column, window)?;
        let lines: Vec<Value> = overlay
            .lines
            .iter()
            .map(|l| json!({ "source_id": l.source_id, "mean": l.mean, "gaps": l.gaps }))
            .collect();
        Ok(with(json!({ "at": overlay.at, "lines": lines }), bounds))
    })
}

/// `/api/sources`: every source with the latest of each report, those
/// chronyd has removed last.
pub(crate) fn sources(path: &Path) -> Result<Value> {
    read(path, |reader| {
        let listed = reader.sources()?;
        // Each refclock another is locked to, by address, and the name
        // of the one locked to it: its PPS, beside which its own offsets
        // are noise.
        let locked_by: HashMap<String, String> = reader
            .refclock_locks()?
            .into_iter()
            .map(|lock| {
                let refclock = lock.refclock.to_string();
                let name = listed
                    .iter()
                    .find(|s| s.address == refclock)
                    .and_then(|s| s.name.clone())
                    .or_else(|| lock.refclock.text())
                    .unwrap_or(refclock);
                (lock.locked_to.to_string(), name)
            })
            .collect();
        let sources: Vec<Value> = listed
            .into_iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "locked_by": locked_by.get(&s.address),
                    "address": s.address,
                    "mode": s.mode,
                    "name": s.name,
                    "first_seen": seconds(s.first_seen),
                    "last_seen": seconds(s.last_seen),
                    "removed": s.removed,
                    "state": s.report.as_ref().map(|(state, _)| state),
                    "report": s.report.as_ref().map(|(_, values)| object(values)),
                    "selection_state": s.selection.as_ref().map(|(state, _)| state),
                    "selection": s.selection.as_ref().map(|(_, values)| object(values)),
                    "stats": s.stats.as_ref().map(object),
                    "ntp": s.ntp.as_ref().map(object),
                })
            })
            .collect();
        Ok(Value::Array(sources))
    })
}

/// `/api/events?from=&to=&limit=`: events oldest first, each with its
/// source's name.
pub(crate) fn events(path: &Path, query: &str) -> Result<Value> {
    let to = number(query, "to")?.unwrap_or_else(now);
    let from = number(query, "from")?.unwrap_or(0.0);
    let limit = count(query, "limit", MAX_EVENTS)?.unwrap_or(DEFAULT_EVENTS);
    read(path, |reader| {
        let names = names(reader)?;
        let events: Vec<Value> = reader
            .events(from, to, limit)?
            .into_iter()
            .map(|e| {
                json!({
                    "at": seconds(e.at),
                    "kind": e.kind,
                    "source_id": e.source_id,
                    "source": e.source_id.and_then(|id| names.get(&id)),
                    "detail": e.detail,
                })
            })
            .collect();
        Ok(Value::Array(events))
    })
}

/// The `p`th percentile of sorted `values`, by linear interpolation
/// between the nearest ranks.
fn percentile(values: &[f64], p: f64) -> Option<f64> {
    let last = values.len().checked_sub(1)?;
    let rank = p / 100.0 * last as f64;
    let below = rank.floor() as usize;
    let above = (below + 1).min(last);
    let fraction = rank - below as f64;
    Some(values[below] + (values[above] - values[below]) * fraction)
}

/// `/api/distribution?table=&column=&from=&to=&source=`: percentiles
/// and a histogram of one column's readings over a range.
pub(crate) fn distribution(path: &Path, query: &str) -> Result<Value> {
    let table = table(query)?;
    let column = one_column(query, table)?;
    let source = source(query, table)?;
    // Not bucketed: the points only fill in the window.
    let asked = asked(query, DEFAULT_POINTS)?;
    read(path, |reader| {
        let (window, bounds) = window(reader, &[table], asked)?;
        let (values, truncated) =
            reader.values(column, source.as_ref(), window.from, window.to, MAX_VALUES)?;
        let percentiles: Vec<Value> = PERCENTILES
            .iter()
            .map(|p| json!({ "p": p, "value": percentile(&values, *p) }))
            .collect();
        let count = values.len() as f64;
        let mean = values.iter().sum::<f64>() / count;
        let deviation = (values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / count).sqrt();
        let histogram = match (
            percentile(&values, HISTOGRAM_FROM),
            percentile(&values, HISTOGRAM_TO),
        ) {
            (Some(lo), Some(hi)) if hi > lo => {
                let width = (hi - lo) / BINS as f64;
                let mut counts = vec![0_u64; BINS];
                let (mut below, mut above) = (0_u64, 0_u64);
                for v in &values {
                    if *v < lo {
                        below += 1;
                    } else if *v > hi {
                        above += 1;
                    } else {
                        let bin = (((v - lo) / width) as usize).min(BINS - 1);
                        counts[bin] += 1;
                    }
                }
                let edges: Vec<f64> = (0..=BINS).map(|n| lo + n as f64 * width).collect();
                json!({ "edges": edges, "counts": counts, "below": below, "above": above })
            }
            _ => Value::Null,
        };
        Ok(with(
            json!({
                "column": column.name(),
                "count": values.len(),
                "truncated": truncated,
                "mean": if values.is_empty() { None } else { Some(mean) },
                "standard_deviation": if values.is_empty() { None } else { Some(deviation) },
                "percentiles": percentiles,
                "histogram": histogram,
            }),
            bounds,
        ))
    })
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use chronymon::event::EventKind;
    use chronymon_control::report::Address;
    use chronymon_control::report::ReferenceId;
    use chronymon_control::report::SourceMode;
    use chronymon_log::chrony_log::Line;
    use chronymon_log::chrony_log::TempcompLine;
    use chronymon_log::chrony_log::TrackingLine;
    use chronymon_log::schema::RefclockLock;
    use chronymon_log::schema::Tempcomp;
    use chronymon_log::writer::Log;

    use super::*;

    #[test]
    fn percentiles_interpolate() {
        let values = [0.0, 10.0, 20.0, 30.0, 40.0];
        assert_eq!(percentile(&values, 0.0), Some(0.0));
        assert_eq!(percentile(&values, 50.0), Some(20.0));
        assert_eq!(percentile(&values, 100.0), Some(40.0));
        assert_eq!(percentile(&values, 12.5), Some(5.0));
        assert_eq!(percentile(&[], 50.0), None);
    }

    /// A path with no database: a request refused never reaches it, and
    /// one that is not refused stops there.
    const NOWHERE: &str = "/nonexistent/chronymon.sqlite";

    /// Why `answer` failed, if it was refused, else None.
    fn refusal(answer: Result<Value>) -> Option<String> {
        let e = answer.expect_err("answered");
        e.downcast_ref::<Refused>().map(ToString::to_string)
    }

    fn history_refusal(query: &str) -> Option<String> {
        refusal(history(Path::new(NOWHERE), query))
    }

    /// Each source's name and `locked_by`, from `/api/sources` of a
    /// database of a PPS and an NMEA refclock and an NTP server, with
    /// `locks` recorded, or none.
    fn locked_by(name: &str, locks: Option<&[RefclockLock]>) -> Vec<(String, Value)> {
        let directory =
            std::env::temp_dir().join(format!("chronymon-api-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let mut log = Log::open(&path).expect("a database");
        log.write(|batch| {
            let at = Timestamp::UNIX_EPOCH;
            for (id, mode) in [
                (*b"PPS\0", SourceMode::Refclock),
                (*b"NMEA", SourceMode::Refclock),
                ([192, 0, 2, 1], SourceMode::Client),
            ] {
                let reference_id = ReferenceId(u32::from_be_bytes(id));
                let address = match mode {
                    SourceMode::Refclock => Address::ReferenceId(reference_id.0),
                    _ => Address::Ip(IpAddr::from(id)),
                };
                batch.source(
                    at,
                    address,
                    reference_id,
                    mode,
                    reference_id.text().as_deref(),
                )?;
            }
            locks.map_or(Ok(()), |locks| batch.refclock_locks(locks))
        })
        .expect("written");
        let answer = sources(&path).expect("sources");
        std::fs::remove_dir_all(&directory).expect("removed");
        answer
            .as_array()
            .expect("an array")
            .iter()
            .map(|s| {
                (
                    s["name"].as_str().unwrap_or_default().to_owned(),
                    s["locked_by"].clone(),
                )
            })
            .collect()
    }

    #[test]
    fn the_tempcomp_fit_is_only_since_the_sensor_changed() {
        const START: i64 = 1_800_000_000;
        const CHANGED: i64 = 600;
        const RESTARTED: i64 = 900;
        let at = |second: i64| Timestamp::new(START + second, 0).expect("in range");
        let sensor = |path: &str| Tempcomp {
            sensor: path.to_owned(),
            interval: "16".to_owned(),
            rest: "0 0 0 0".to_owned(),
        };
        let directory =
            std::env::temp_dir().join(format!("chronymon-api-tempcomp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join("test.sqlite");
        let mut log = Log::open(&path).expect("a database");
        log.write(|batch| {
            batch.tempcomp(at(0), Some(&sensor("/sys/class/hwmon/hwmon1/temp1_input")))?;
            batch.event(at(RESTARTED), EventKind::ChronydUp, None, None)?;
            batch.tempcomp(
                at(CHANGED),
                Some(&sensor("/sys/class/hwmon/hwmon2/temp1_input")),
            )?;
            for second in (0..1200).step_by(16) {
                batch.log_line(&Line::Tempcomp(TempcompLine {
                    at: at(second),
                    temperature: 40_000.0 + second as f64,
                    compensation: 0.0,
                }))?;
                batch.log_line(&Line::Tracking(TrackingLine {
                    at: at(second + 5),
                    reference: "PPS".to_owned(),
                    stratum: 1,
                    frequency: second as f64 * 1e-3,
                    skew: 0.01,
                    offset: 1e-6,
                    leap: 'N',
                    combined_sources: 1,
                    offset_sd: 1e-7,
                    remaining_correction: 0.0,
                    root_delay: 1e-9,
                    root_dispersion: 1e-5,
                    max_error: 1e-5,
                }))?;
            }
            Ok(())
        })
        .expect("written");
        let got = tempcomp_fit(&path, "").expect("a fit");
        // A range all before the cut: nothing fitted, and the cut said.
        let before = tempcomp_fit(&path, &format!("from={START}&to={}", START + CHANGED - 1))
            .expect("an answer");
        std::fs::remove_dir_all(&directory).expect("removed");
        assert_eq!(before["fitted"], Value::Null);
        assert_eq!(before["since"], json!((START + CHANGED) as f64));
        let since = (START + CHANGED) as f64;
        assert_eq!(got["since"], json!(since));
        let fitted: Vec<f64> = got["fitted"]["pairs"]["at"]
            .as_array()
            .expect("pairs")
            .iter()
            .filter_map(Value::as_f64)
            .collect();
        assert!(fitted.len() > 30);
        // Few enough to give them all.
        assert_eq!(got["stride"], json!(1));
        assert_eq!(got["fitted"]["count"], json!(fitted.len()));
        assert!(fitted.iter().all(|t| *t >= since));
        // Those after chronyd came up, within its hour of settling.
        let restarted = (START + RESTARTED) as f64;
        assert_eq!(
            got["fitted"]["settling"],
            json!(fitted.iter().filter(|t| **t >= restarted).count())
        );
        assert!(fitted.iter().any(|t| *t < restarted));
    }

    #[test]
    fn a_refclock_locked_to_is_marked_with_the_one_locked_to_it() {
        let pps = ReferenceId(u32::from_be_bytes(*b"PPS\0"));
        let nmea = ReferenceId(u32::from_be_bytes(*b"NMEA"));
        let paired = [RefclockLock {
            refclock: pps,
            locked_to: nmea,
        }];
        let null = Value::Null;
        assert_eq!(
            locked_by("paired", Some(&paired)),
            [
                ("PPS".to_owned(), null.clone()),
                ("NMEA".to_owned(), json!("PPS")),
                (String::new(), null.clone()),
            ]
        );
        // A lone NMEA, and a database no daemon has read a configuration
        // into: none is.
        for locks in [Some(&[][..]), None] {
            assert!(
                locked_by("lone", locks).iter().all(|(_, by)| by.is_null()),
                "{locks:?}"
            );
        }
    }

    #[test]
    fn the_selected_source_unreachable_only_once_it_answers_none_of_8_polls() {
        let source = |state: &str, reachability: f64| Source {
            id: 0,
            address: "192.0.2.1".to_owned(),
            mode: "client".to_owned(),
            name: None,
            first_seen: 0,
            last_seen: 0,
            removed: false,
            report: Some((state.to_owned(), vec![(REACHABILITY, reachability)])),
            selection: None,
            stats: None,
            ntp: None,
        };
        assert!(selected_unreachable(&[source("selected", 0.0)]));
        // 0o360: its last 4 polls lost, ordinary loss on tare.
        assert!(!selected_unreachable(&[source(
            "selected",
            f64::from(0o360)
        )]));
        assert!(!selected_unreachable(&[source("not_combined", 0.0)]));
        assert!(!selected_unreachable(&[]));
    }

    #[test]
    fn on_backups_while_no_refclock_of_its_own_is_selected() {
        let source = |address: &str, mode: &str, state: &str| Source {
            id: 0,
            address: address.to_owned(),
            mode: mode.to_owned(),
            name: None,
            first_seen: 0,
            last_seen: 0,
            removed: false,
            report: Some((state.to_owned(), Vec::new())),
            selection: None,
            stats: None,
            ntp: None,
        };
        // A PPS locked to an NMEA, and an NTP server.
        let paired = ["4E4D4541".to_owned()];
        let sources = |pps: &str, ntp: &str| {
            vec![
                source("50505300", "refclock", pps),
                source("4E4D4541", "refclock", "nonselectable"),
                source("192.0.2.1", "client", ntp),
            ]
        };
        assert!(!on_backups(&sources("selected", "not_combined"), &paired));
        assert!(on_backups(&sources("nonselectable", "selected"), &paired));
        // No refclock of its own: NTP is all there is.
        assert!(!on_backups(
            &sources("nonselectable", "selected")[1..],
            &paired
        ));
        // An NMEA nothing is locked to is a refclock of its own.
        assert!(on_backups(&sources("selected", "selected")[1..], &[]));
        // gpsd's PPS over SHM selected, a kernel PPS locked to it
        // `noselect` (issue #77): the partner is the clock.
        let psm = ["50534D00".to_owned()];
        let gpsd = [
            source("50505300", "refclock", "nonselectable"),
            source("50534D00", "refclock", "selected"),
            source("47505300", "refclock", "nonselectable"),
            source("192.0.2.1", "client", "nonselectable"),
        ];
        assert!(!on_backups(&gpsd, &psm));
    }

    #[test]
    fn a_column_asked_for_twice_is_refused() {
        let why = history_refusal("columns=poll,stratum,poll&table=source_sample");
        assert_eq!(why.as_deref(), Some("poll is in columns= twice"));
        // A small request repeating a column hundreds of times.
        let many = vec!["skew"; 600].join(",");
        assert!(history_refusal(&format!("columns={many}")).is_some());
        let why = history_refusal("columns=frequency&fill=log_tracking&fill_columns=skew,skew");
        assert_eq!(why.as_deref(), Some("skew is in fill_columns= twice"));
    }

    #[test]
    fn too_many_points_or_cells_are_refused() {
        let why = history_refusal(&format!("columns=skew&points={}", MAX_POINTS + 1));
        assert_eq!(
            why,
            Some(format!(
                "points={} is more than {MAX_POINTS}",
                MAX_POINTS + 1
            ))
        );
        assert!(history_refusal("columns=skew&points=-1").is_some());
        assert!(history_refusal("columns=skew&points=1e9").is_some());
        // Every column of tracking and of its log, each once, at the most
        // points: more than one answer may cost.
        let tracking = Table::Tracking.columns().join(",");
        let logged = Table::LogTracking.columns().join(",");
        let all = format!("columns={tracking}&fill=log_tracking&fill_columns={logged}");
        let cells =
            (Table::Tracking.columns().len() + Table::LogTracking.columns().len()) * MAX_POINTS;
        assert!(cells > MAX_CELLS);
        assert!(history_refusal(&format!("{all}&points={MAX_POINTS}")).is_some());
        // At fewer points, the same columns are answered.
        assert_eq!(
            history_refusal(&format!("{all}&points={DEFAULT_POINTS}")),
            None
        );
    }

    #[test]
    fn what_the_pages_ask_for_reaches_the_database() {
        // Live's default columns and their log's, at the most points.
        let live = "table=tracking&columns=last_offset,frequency,skew,rms_offset,root_delay,root_dispersion\
                    &points=5000&from=0&to=100&fill=log_tracking\
                    &fill_columns=offset,frequency,skew,root_delay,root_dispersion";
        assert_eq!(history_refusal(live), None);
        assert_eq!(
            refusal(overlay(
                Path::new(NOWHERE),
                "table=ntp_sample&column=offset&points=5000"
            )),
            None
        );
        assert_eq!(
            refusal(events(Path::new(NOWHERE), "limit=500&from=0")),
            None
        );
    }

    #[test]
    fn every_other_parameter_is_checked() {
        let nowhere = Path::new(NOWHERE);
        for query in [
            "columns=skew&from=yesterday",
            "columns=skew&to=inf",
            "columns=skew&from=10&to=5",
            "columns=",
            "table=nope&columns=skew",
            "columns=nope",
            "table=ntp_sample&columns=offset&source=one",
            "columns=frequency&fill=log_tracking",
            "columns=frequency&fill=nope&fill_columns=skew",
        ] {
            assert!(history_refusal(query).is_some(), "{query}");
        }
        for answer in [
            overlay(nowhere, "table=tracking&column=skew"),
            overlay(nowhere, "table=ntp_sample"),
            overlay(
                nowhere,
                &format!("table=ntp_sample&column=offset&points={}", MAX_POINTS + 1),
            ),
            events(nowhere, &format!("limit={}", MAX_EVENTS + 1)),
            events(nowhere, "limit=many"),
            events(nowhere, "from=x"),
            keys(nowhere, "table=nope"),
            distribution(nowhere, "column=nope"),
            distribution(nowhere, "column=skew&to=now"),
        ] {
            assert!(refusal(answer).is_some());
        }
    }

    #[test]
    fn stale_after_two_missed_polls_ten_seconds_and_a_batch() {
        assert_eq!(stale_after(None, None), 10.0);
        assert_eq!(stale_after(Some(1.0), None), 10.0);
        assert_eq!(stale_after(Some(5.0), None), 10.0);
        assert_eq!(stale_after(Some(20.0), None), 40.0);
        // And the polls a batch holds back.
        assert_eq!(stale_after(Some(1.0), Some(1.0)), 10.0);
        assert_eq!(stale_after(Some(1.0), Some(30.0)), 39.0);
        assert_eq!(stale_after(Some(20.0), Some(40.0)), 60.0);
    }
}
