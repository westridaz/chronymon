//! Other NTP servers on the network that chronymond cannot run on:
//! appliances whose status it reads over HTTP, on a thread of its own
//! so a slow or unreachable one never holds up a poll.  `CenterClick`'s
//! NTP appliances (NTP200/250, NTP220/270, NTP320/370/390) give it as
//! JSON at `/json`, the page their web view's "System JSON" links to.

use std::str::FromStr;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use chronymon_log::writer::ApplianceStatus;
use chronymon_log::writer::Batch;
use jiff::Timestamp;
use serde_json::Value;

/// How often each appliance is read.
const EVERY: Duration = Duration::from_secs(60);
/// How long a read may take.
const TIMEOUT: Duration = Duration::from_secs(10);
/// The path of the status JSON.
const STATUS_PATH: &str = "/json";
/// Seconds a minute: `CenterClick` gives packet rates a minute.
const MINUTE: f64 = 60.0;
/// Milliseconds a second: and jitter in milliseconds.
const MILLI: f64 = 1e-3;

/// An appliance to read: the name it is shown by, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Appliance {
    name: String,
    url: String,
}

impl FromStr for Appliance {
    type Err = String;

    /// `NAME=URL`, or a bare URL or host, named by its host.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        let (name, url) = match text.split_once('=') {
            Some((name, url)) => (name.trim().to_owned(), url.trim().to_owned()),
            None => {
                let host = text
                    .trim_start_matches("http://")
                    .trim_start_matches("https://");
                (
                    host.split(['/', ':']).next().unwrap_or(host).to_owned(),
                    text.to_owned(),
                )
            }
        };
        let url = if url.contains("://") {
            url
        } else {
            format!("http://{url}")
        };
        if name.is_empty() || url.len() <= "http://".len() {
            return Err(format!(
                "{text:?} is not NAME=URL, such as ntp1=http://10.0.50.11"
            ));
        }
        Ok(Self {
            name,
            url: url.trim_end_matches('/').to_owned(),
        })
    }
}

impl Appliance {
    /// The name it is shown by.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
}

/// The reading thread's findings, as they arrive.
#[derive(Debug)]
pub(crate) struct Appliances {
    read: mpsc::Receiver<(Timestamp, ApplianceStatus)>,
}

impl Appliances {
    /// Start reading `appliances`.
    pub(crate) fn start(appliances: Vec<Appliance>) -> std::io::Result<Self> {
        let (send, read) = mpsc::channel();
        thread::Builder::new()
            .name("chronymond-appliances".to_owned())
            .spawn(move || read_forever(&appliances, &send))?;
        Ok(Self { read })
    }

    /// Record whatever arrived since the last poll.
    pub(crate) fn poll(&self, batch: &Batch<'_>) -> chronymon_log::error::Result<()> {
        for (at, status) in self.read.try_iter() {
            batch.appliance(at, &status)?;
        }
        Ok(())
    }
}

fn read_forever(appliances: &[Appliance], send: &mpsc::Sender<(Timestamp, ApplianceStatus)>) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .user_agent(concat!("chronymon/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    // Whether each was failing, so a failure is said once.
    let mut failing = vec![false; appliances.len()];
    loop {
        for (appliance, failing) in appliances.iter().zip(failing.iter_mut()) {
            let url = format!("{}{STATUS_PATH}", appliance.url);
            let status = match get(&agent, &url).and_then(|body| parse(&appliance.name, &body)) {
                Ok(status) => {
                    if *failing {
                        eprintln!("chronymond: appliance {}: read again", appliance.name);
                        *failing = false;
                    }
                    status
                }
                Err(e) => {
                    if !*failing {
                        eprintln!("chronymond: appliance {}: {e}", appliance.name);
                        *failing = true;
                    }
                    ApplianceStatus {
                        name: appliance.name.clone(),
                        error: Some(e),
                        ..ApplianceStatus::default()
                    }
                }
            };
            if send.send((Timestamp::now(), status)).is_err() {
                return;
            }
        }
        thread::sleep(EVERY);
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

/// A `CenterClick` appliance's `/json`, as `name`'s status.  Every field
/// is optional: a model or a release without one leaves it NULL.
fn parse(name: &str, body: &str) -> Result<ApplianceStatus, String> {
    let json: Value = serde_json::from_str(body).map_err(|e| format!("not JSON: {e}"))?;
    let at = |path: &[&str]| path.iter().try_fold(&json, |v, key| v.get(key));
    let text = |path: &[&str]| at(path).and_then(Value::as_str).map(str::to_owned);
    let number = |path: &[&str]| at(path).and_then(Value::as_f64).filter(|v| v.is_finite());
    let whole = |path: &[&str]| at(path).and_then(Value::as_i64);
    // Temperatures in the unit the appliance was set to show.
    let fahrenheit = text(&["UNIT_TEMP"]).is_some_and(|u| u.eq_ignore_ascii_case("f"));
    let celsius = |v: f64| {
        if fahrenheit {
            (v - 32.0) * 5.0 / 9.0
        } else {
            v
        }
    };
    // Clients tracked: IPv4 and IPv6 together, as `count2` has them;
    // `count` stops at what the appliance keeps.
    let clients =
        whole(&["ntp", "client", "count2"]).or_else(|| whole(&["ntp", "client", "count"]));
    if at(&["ntp"]).is_none() {
        return Err("no ntp in the status: not a CenterClick appliance's /json".to_owned());
    }
    Ok(ApplianceStatus {
        name: name.to_owned(),
        error: None,
        model: text(&["SKU"]),
        version: text(&["SWVER"]),
        uptime: whole(&["uptime_sec"]),
        status: text(&["ntp", "status"]),
        stratum: whole(&["ntp", "stratum"]),
        leap: text(&["ntp", "leap"]),
        clock_jitter: number(&["ntp", "jitter"]).map(|v| v * MILLI),
        system_jitter: number(&["ntp", "sys_jitter"]).map(|v| v * MILLI),
        pll_frequency: number(&["ntp", "pllfreq"]),
        rx_rate: number(&["ntp", "rxpkt"]).map(|v| v / MINUTE),
        tx_rate: number(&["ntp", "txpkt"]).map(|v| v / MINUTE),
        clients,
        gnss_mode: text(&["gps", "mode"]),
        sats_seen: whole(&["gps", "sat_seen"]),
        sats_used: whole(&["gps", "sat_used"]),
        snr_mean: number(&["gps", "ss_ave"]),
        temperature: number(&["temp", "soc"]).map(celsius),
        power: number(&["power", "dc"]),
        cpu: number(&["cpu", "used"]).map(|v| v / 100.0),
        memory_used: number(&["mem", "used"]),
        memory_total: number(&["mem", "total"]),
    })
}

#[cfg(test)]
mod tests {
    use super::Appliance;
    use super::parse;

    /// The shape of a `CenterClick` NTP250's /json, as its demo serves it,
    /// trimmed.
    const STATUS: &str = r#"{"SKU":"NTP250","SWVER":"2.28.4","UNIT_TEMP":"f","uptime_sec":947673,
        "cpu":{"used":4.51},"mem":{"total":512,"used":239.96},"power":{"dc":11.77},
        "temp":{"soc":106.45},
        "gps":{"mode":"3d-fix","sat_seen":27,"sat_used":14,"ss_ave":44.8},
        "ntp":{"stratum":1,"status":"good","leap":"none","jitter":0.200349,"sys_jitter":2.272983,
            "pllfreq":-27.149,"rxpkt":2074.64,"txpkt":2074.33,
            "client":{"count":1000000,"count2":1028907}}}"#;

    #[test]
    fn reads_a_centerclick_status() {
        let status = parse("ntp3", STATUS).expect("parsed");
        assert_eq!(status.name, "ntp3");
        assert_eq!(status.model.as_deref(), Some("NTP250"));
        assert_eq!(status.stratum, Some(1));
        assert_eq!(status.status.as_deref(), Some("good"));
        assert_eq!(status.clients, Some(1_028_907));
        assert_eq!(status.sats_used, Some(14));
        let near = |a: Option<f64>, b: f64| (a.expect("a value") - b).abs() < 1e-6;
        assert!(near(status.clock_jitter, 0.000_200_349));
        assert!(near(status.rx_rate, 2074.64 / 60.0));
        assert!(near(status.temperature, (106.45 - 32.0) * 5.0 / 9.0));
        assert!(near(status.cpu, 0.0451));
    }

    #[test]
    fn refuses_what_is_not_an_appliance_status() {
        assert!(parse("x", "<html>").is_err());
        assert!(parse("x", r#"{"SKU":"thing"}"#).is_err());
    }

    #[test]
    fn names_an_appliance_or_takes_its_host() {
        let named: Appliance = "ntp1=http://10.0.50.11/".parse().expect("parsed");
        assert_eq!(
            (named.name.as_str(), named.url.as_str()),
            ("ntp1", "http://10.0.50.11")
        );
        let bare: Appliance = "ntp2".parse().expect("parsed");
        assert_eq!(
            (bare.name.as_str(), bare.url.as_str()),
            ("ntp2", "http://ntp2")
        );
        let https: Appliance = "https://ntp3:8443".parse().expect("parsed");
        assert_eq!(
            (https.name.as_str(), https.url.as_str()),
            ("ntp3", "https://ntp3:8443")
        );
        assert!("=http://x".parse::<Appliance>().is_err());
    }
}
