//! The NTP Pool's score of this server, fetched from the pool's scores
//! API (`https://www.ntppool.org/scores/IP/json`) on a thread of its
//! own, so a slow or unreachable site never holds up a poll.

use std::net::IpAddr;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use chronymon_log::writer::Batch;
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
const SITE: &str = "https://www.ntppool.org";

/// The fetching thread's scores, as they arrive.
#[derive(Debug)]
pub(crate) struct Pool {
    address: IpAddr,
    scores: mpsc::Receiver<Vec<PoolScore>>,
}

impl Pool {
    /// Start fetching the score of `address`.
    pub(crate) fn start(address: IpAddr) -> std::io::Result<Self> {
        let (send, scores) = mpsc::channel();
        thread::Builder::new()
            .name("chronymond-pool".to_owned())
            .spawn(move || fetch_forever(address, &send))?;
        Ok(Self { address, scores })
    }

    /// Record whatever scores arrived since the last poll.
    pub(crate) fn poll(&self, batch: &Batch<'_>) -> chronymon_log::error::Result<()> {
        for scores in self.scores.try_iter() {
            batch.pool_scores(&self.address.to_string(), &scores)?;
        }
        Ok(())
    }
}

fn fetch_forever(address: IpAddr, send: &mpsc::Sender<Vec<PoolScore>>) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .user_agent(concat!("chronymon/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let url = format!("{SITE}/scores/{address}/json?limit={LIMIT}");
    let mut failing = false;
    loop {
        let wait = match fetch(&agent, &url) {
            Ok(scores) => {
                if failing {
                    eprintln!("chronymond: pool score: fetched again");
                    failing = false;
                }
                if send.send(scores).is_err() {
                    return;
                }
                EVERY
            }
            Err(e) => {
                if !failing {
                    eprintln!("chronymond: pool score: {e}");
                    failing = true;
                }
                RETRY
            }
        };
        thread::sleep(wait);
    }
}

fn fetch(agent: &ureq::Agent, url: &str) -> Result<Vec<PoolScore>, String> {
    let body = agent
        .get(url)
        .call()
        .map_err(|e| format!("{url}: {e}"))?
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("{url}: {e}"))?;
    parse(&body)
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
}
