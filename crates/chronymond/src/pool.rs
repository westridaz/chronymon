//! The NTP Pool's score of this server, fetched from the pool's scores
//! API (`https://www.ntppool.org/scores/IP/json`) on a thread of its
//! own, so a slow or unreachable site never holds up a poll.

use std::net::IpAddr;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use chronymon_log::writer::Batch;
use chronymon_log::writer::PoolMonitor;
use chronymon_log::writer::PoolScore;
use jiff::Timestamp;
use serde_json::Value;

/// How often the score is fetched: the pool's monitors score a server
/// every few minutes, and its API is cached for about as long.
const EVERY: Duration = Duration::from_secs(15 * 60);
/// After a failure, how long before trying again.
const RETRY: Duration = Duration::from_secs(5 * 60);
/// How long a fetch may take.
const TIMEOUT: Duration = Duration::from_secs(20);
/// Scores asked for each time: more than fit between two fetches.
const LIMIT: u32 = 100;
/// History entries asked for with the monitors: enough for each one's
/// newest.
const MONITORS_LIMIT: u32 = 200;
const SITE: &str = "https://www.ntppool.org";

/// One fetch's findings: the server's score history, and its monitors.
#[derive(Debug)]
struct Fetched {
    scores: Vec<PoolScore>,
    /// None when the monitors' fetch failed and the score's did not.
    monitors: Option<Vec<PoolMonitor>>,
}

/// The fetching threads' findings, as they arrive, each by the address
/// it is of.
#[derive(Debug)]
pub(crate) struct Pool {
    fetched: mpsc::Receiver<(IpAddr, Fetched)>,
}

impl Pool {
    /// Start fetching the scores of `addresses`, each on a thread of its
    /// own.
    pub(crate) fn start(addresses: &[IpAddr]) -> std::io::Result<Self> {
        let (send, fetched) = mpsc::channel();
        for &address in addresses {
            let send = send.clone();
            thread::Builder::new()
                .name("chronymond-pool".to_owned())
                .spawn(move || fetch_forever(address, &send))?;
        }
        Ok(Self { fetched })
    }

    /// Record whatever arrived since the last poll.
    pub(crate) fn poll(&self, batch: &Batch<'_>) -> chronymon_log::error::Result<()> {
        for (address, fetched) in self.fetched.try_iter() {
            let address = address.to_string();
            batch.pool_scores(&address, &fetched.scores)?;
            if let Some(monitors) = &fetched.monitors {
                batch.pool_monitors(&address, monitors)?;
            }
        }
        Ok(())
    }
}

fn fetch_forever(address: IpAddr, send: &mpsc::Sender<(IpAddr, Fetched)>) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .user_agent(concat!("chronymon/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let url = format!("{SITE}/scores/{address}/json?limit={LIMIT}");
    let monitors_url = format!("{SITE}/scores/{address}/json?monitor=*&limit={MONITORS_LIMIT}");
    let mut failing = false;
    loop {
        let wait = match get(&agent, &url).and_then(|body| parse(&body)) {
            Ok(scores) => {
                if failing {
                    eprintln!("chronymond: pool score of {address}: fetched again");
                    failing = false;
                }
                let monitors = get(&agent, &monitors_url)
                    .and_then(|body| parse_monitors(&body))
                    .ok();
                if send.send((address, Fetched { scores, monitors })).is_err() {
                    return;
                }
                EVERY
            }
            Err(e) => {
                if !failing {
                    eprintln!("chronymond: pool score of {address}: {e}");
                    failing = true;
                }
                RETRY
            }
        };
        thread::sleep(wait);
    }
}

fn get(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    agent
        .get(url)
        .call()
        .map_err(|e| format!("{url}: {e}"))?
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("{url}: {e}"))
}

/// The monitors in the API's answer for every monitor (`monitor=*`):
/// each with its status, score and mean round trip, and the offset and
/// round trip of its newest entry in `history`.
fn parse_monitors(body: &str) -> Result<Vec<PoolMonitor>, String> {
    let value: Value = serde_json::from_str(body).map_err(|e| format!("not JSON: {e}"))?;
    let monitors = value
        .get("monitors")
        .and_then(Value::as_array)
        .ok_or("no monitors in the answer")?;
    let history = value.get("history").and_then(Value::as_array);
    let newest = |id: i64| {
        history?
            .iter()
            .filter(|h| h.get("monitor_id").and_then(Value::as_i64) == Some(id))
            .max_by_key(|h| h.get("ts").and_then(Value::as_i64).unwrap_or(0))
    };
    Ok(monitors
        .iter()
        .filter_map(|m| {
            let id = m.get("id")?.as_i64()?;
            let text = |name: &str| m.get(name).and_then(Value::as_str).unwrap_or("").to_owned();
            let last = newest(id);
            Some(PoolMonitor {
                id,
                name: text("name"),
                kind: text("type"),
                status: text("status"),
                score: m.get("score").and_then(Value::as_f64),
                avg_rtt: m.get("avg_rtt").and_then(Value::as_f64),
                at: m
                    .get("ts")
                    .and_then(Value::as_str)
                    .and_then(|ts| ts.parse::<Timestamp>().ok()),
                offset: last.and_then(|h| h.get("offset")).and_then(Value::as_f64),
                rtt: last.and_then(|h| h.get("rtt")).and_then(Value::as_f64),
            })
        })
        .collect())
}

/// The scores in the API's answer: its `history`, each with its time,
/// score, step and, if given, offset.
fn parse(body: &str) -> Result<Vec<PoolScore>, String> {
    let value: Value = serde_json::from_str(body).map_err(|e| format!("not JSON: {e}"))?;
    let history = value
        .get("history")
        .and_then(Value::as_array)
        .ok_or("no history in the answer")?;
    Ok(history
        .iter()
        .filter_map(|entry| {
            Some(PoolScore {
                at: Timestamp::from_second(entry.get("ts")?.as_i64()?).ok()?,
                score: entry.get("score")?.as_f64()?,
                step: entry.get("step").and_then(Value::as_f64).unwrap_or(0.0),
                offset: entry.get("offset").and_then(Value::as_f64),
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_scores_api() {
        // As www.ntppool.org answered for this server, 2026-12-18.
        let body = r#"{"history":[{"ts":1797624891,"step":1,"score":20,"monitor_id":24},
            {"ts":1797622222,"step":-2,"score":18.5,"offset":0.000012,"monitor_id":24}],
            "monitors":[{"id":24,"name":"recentmedian","type":"score","score":20}],
            "server":{"ip":"2a02:a469:614a:5::10"}}"#;
        let scores = parse(body).expect("scores");
        assert_eq!(scores.len(), 2);
        assert_eq!(scores[0].at.as_second(), 1_797_624_891);
        assert_eq!(
            (scores[0].score, scores[0].step, scores[0].offset),
            (20.0, 1.0, None)
        );
        assert_eq!(scores[1].offset, Some(0.000_012));
        assert!(parse("{}").is_err());
    }

    #[test]
    fn parses_the_monitors() {
        // The shape www.ntppool.org answered with for monitor=*,
        // 2026-12-19.
        let body = r#"{"history":[
            {"ts":1797670002,"offset":0.0000025,"step":1,"score":20,"monitor_id":85,"status":"testing","rtt":11.2},
            {"ts":1797660000,"offset":0.0004,"step":1,"score":20,"monitor_id":85,"status":"testing","rtt":12.0}],
            "monitors":[
            {"id":85,"name":"deksf1-1a6a7hp","type":"monitor","ts":"2026-12-19T08:46:40Z","score":20,"status":"testing","avg_rtt":11.319},
            {"id":24,"name":"recentmedian","type":"score","ts":"2026-12-19T08:40:00Z","score":20,"status":"active"}],
            "server":{"ip":"2a02:a469:614a:5::10"}}"#;
        let monitors = parse_monitors(body).expect("monitors");
        assert_eq!(monitors.len(), 2);
        let m = &monitors[0];
        assert_eq!(
            (m.id, m.name.as_str(), m.status.as_str()),
            (85, "deksf1-1a6a7hp", "testing")
        );
        assert_eq!(
            (m.offset, m.rtt),
            (Some(0.000_002_5), Some(11.2)),
            "the newest"
        );
        assert_eq!(m.at.map(|t| t.as_second()), Some(1_797_670_000));
        assert_eq!(monitors[1].offset, None);
    }
}
