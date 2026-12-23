//! chronymon-web: a browser view of chronymon's database.
//!
//! Serves pages and some JSON.  The pages do the drawing, because a
//! browser already knows how to draw.  The server reads the database
//! the daemon writes and nothing else: no socket to chronyd, so no way
//! to send it a command from here, which is deliberate.  A page on a
//! TCP port has none of the authorization chronyd's socket does.

use std::hash::BuildHasher as _;
use std::hash::Hasher as _;
use std::hash::RandomState;
use std::path::Path;
use std::path::PathBuf;
use std::sync::LazyLock;

use crate::viewer::PublicView;
use crate::viewer::is_public;
use anyhow::Result;
use chronymon_http::Response;
use clap::Parser;
use serde_json::Value;
use serde_json::json;

mod api;
mod health;
mod metrics;
mod tempcomp;
mod traffic;
mod viewer;

/// The pages, built in rather than read from disk: one file to install,
/// and a running server cannot be made to serve something else by
/// writing to a directory it happens to have.
const LIVE: &str = include_str!("index.html");
/// Every source, a table and their measurements overlaid.
const SOURCES: &str = include_str!("sources.html");
/// One source's measurements and regression.
const SOURCE: &str = include_str!("source.html");
/// Each refclock's samples, from chronyd's log.
const REFCLOCKS: &str = include_str!("refclocks.html");
/// tempcomp's temperature and the clock's frequency against it.
const TEMPERATURE: &str = include_str!("temperature.html");
/// The events over a range.
const JOURNAL: &str = include_str!("journal.html");
/// Percentiles and histograms over a range.
const DISTRIBUTION: &str = include_str!("distribution.html");
const TRAFFIC: &str = include_str!("traffic.html");
const HEALTH: &str = include_str!("health.html");

/// The GPS receiver: its fix, its satellites in their orbits and in the
/// sky, and their signals.
const GPS: &str = include_str!("gps.html");

/// One appliance's dashboard, for a database that watches it alone.
const APPLIANCE: &str = include_str!("appliance.html");

/// That appliance's NTP sources.
const APPLIANCE_SOURCES: &str = include_str!("appliance-sources.html");

/// This server and the other NTP servers chronymond reads, side by side.
const SERVERS: &str = include_str!("servers.html");
/// One screen for an unattended display: the clock's state in large
/// type and its history, with nothing to click; or other pages in turn.
const KIOSK: &str = include_str!("kiosk.html");

/// The kiosk as served: its stylesheet and this server's scripts
/// inlined, so a reload paints from one answer and waits on no other
/// request, which a signage player shows as a white screen.
static KIOSK_SERVED: LazyLock<String> = LazyLock::new(|| inlined(KIOSK));

/// What `inlined` replaces: each tag, and the element and text it
/// becomes.
const INLINED: [(&str, &str, &str); 3] = [
    (
        "<link rel=\"stylesheet\" href=\"/style.css\">",
        "style",
        STYLE,
    ),
    ("<script src=\"/common.js\"></script>", "script", COMMON),
    ("<script src=\"/charts.js\"></script>", "script", CHARTS),
];

/// `page` with the files `INLINED` names written into it.
fn inlined(page: &str) -> String {
    INLINED
        .iter()
        .fold(page.to_owned(), |page, (tag, element, text)| {
            page.replace(tag, &format!("<{element}>\n{text}</{element}>"))
        })
}

/// Shared by every page.
const STYLE: &str = include_str!("style.css");
/// The status strip, the range control and the lifecycle.
const COMMON: &str = include_str!("common.js");
/// Axes, stacks and event marks.
const CHARTS: &str = include_str!("charts.js");

/// The GPS page's orbital view, a module the page imports.
const GLOBE: &str = include_str!("globe.js");

const HTML: &str = "text/html; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";
const JAVASCRIPT: &str = "text/javascript; charset=utf-8";
const JSON: &str = "application/json; charset=utf-8";
const PROMETHEUS: &str = "text/plain; version=0.0.4; charset=utf-8";
const UNAVAILABLE: &str = "503 Service Unavailable";

/// Options, each also settable in the environment, which is how
/// `/etc/default/chronymon-web` sets them.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    /// The database chronymond writes.  Opened to read, never created;
    /// this user needs to be in the database's group.
    #[arg(
        long,
        env = "CHRONYMON_WEB_DATABASE",
        default_value = "/var/lib/chronymon/chronymon.sqlite"
    )]
    database: PathBuf,

    /// Address to serve on.
    ///
    /// Localhost by default.  The pages have no authentication of their
    /// own, so reaching them from elsewhere should be a deliberate
    /// change here (0.0.0.0:8323) or an SSH tunnel, not an accident.
    #[arg(long, env = "CHRONYMON_WEB_LISTEN", default_value = "127.0.0.1:8323")]
    listen: String,

    /// Who gets the public view, without clients' addresses, the LAN's
    /// busiest clients or the database's path: `auto`, visitors not on
    /// the LAN, through a reverse proxy on the LAN by the client it
    /// forwards for (`X-Forwarded-For`, `X-Real-IP` or `Forwarded`);
    /// `always`; or `never`.
    #[arg(long, env = "CHRONYMON_WEB_PUBLIC", value_enum, default_value_t = PublicView::Auto)]
    public: PublicView,
}

/// The first year of the project's copyright.
const COPYRIGHT_FROM: u16 = 2026;

/// What every page's colophon shows, from the package metadata.
fn about(cli: &Cli, public: bool) -> Value {
    let holders: Vec<&str> = env!("CARGO_PKG_AUTHORS")
        .split(':')
        .map(|author| author.split(" <").next().unwrap_or(author).trim())
        .collect();
    json!({
        "copyright": format!("{COPYRIGHT_FROM} {}", holders.join(", ")),
        "license": env!("CARGO_PKG_LICENSE"),
        "version": env!("CARGO_PKG_VERSION"),
        "database": (!public).then(|| cli.database.display().to_string()),
        "public": public,
        "watched": api::watched(&cli.database),
    })
}

/// Wrap a result as JSON, reporting a failure as data rather than as an
/// HTTP error: the page can then say what went wrong in the place the
/// value would have been, instead of silently showing nothing.  A
/// request refused is a 400, with the same body.
fn json(result: Result<Value>) -> Response {
    match result {
        Ok(value) => Response::ok(JSON, value.to_string()),
        Err(e) => {
            let body = failure(&e).to_string();
            if e.downcast_ref::<api::Refused>().is_some() {
                Response::bad_request(JSON, body)
            } else {
                Response::ok(JSON, body)
            }
        }
    }
}

/// A failure as [`json`] says it.
fn failure(e: &anyhow::Error) -> Value {
    json!({ "error": format!("{e:#}") })
}

/// This run of the server, random.  Every status answer names it: a page
/// that sees another reloads, as the server it was loaded from, and so
/// perhaps the page itself, has been replaced.
static INSTANCE: LazyLock<String> =
    LazyLock::new(|| format!("{:016x}", RandomState::new().build_hasher().finish()));

/// `/api/status`, answered or failed, with [`INSTANCE`].
fn status(database: &Path) -> Response {
    let mut body = api::status(database).unwrap_or_else(|e| failure(&e));
    body["instance"] = json!(*INSTANCE);
    Response::ok(JSON, body.to_string())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    eprintln!(
        "chronymon-web: version {}, serving http://{}/ from {}",
        env!("CARGO_PKG_VERSION"),
        cli.listen,
        cli.database.display()
    );
    let listen = cli.listen.clone();
    chronymon_http::serve(&listen, move |request| {
        let target = request.target.as_str();
        let public = is_public(request, cli.public);
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let database = &cli.database;
        match path {
            "/" => match api::watched(database) {
                Some(_) => Response::ok(HTML, APPLIANCE.to_owned()),
                None => Response::ok(HTML, LIVE.to_owned()),
            },
            "/sources" => match api::watched(database) {
                Some(_) => Response::ok(HTML, APPLIANCE_SOURCES.to_owned()),
                None => Response::ok(HTML, SOURCES.to_owned()),
            },
            "/source" => Response::ok(HTML, SOURCE.to_owned()),
            "/refclocks" => Response::ok(HTML, REFCLOCKS.to_owned()),
            "/temperature" => Response::ok(HTML, TEMPERATURE.to_owned()),
            "/journal" => Response::ok(HTML, JOURNAL.to_owned()),
            "/distribution" => Response::ok(HTML, DISTRIBUTION.to_owned()),
            "/traffic" => Response::ok(HTML, TRAFFIC.to_owned()),
            "/health" => Response::ok(HTML, HEALTH.to_owned()),
            "/gps" => Response::ok(HTML, GPS.to_owned()),
            "/servers" => Response::ok(HTML, SERVERS.to_owned()),
            "/kiosk" => Response::ok(HTML, KIOSK_SERVED.clone()),
            "/style.css" => Response::ok(CSS, STYLE.to_owned()),
            "/common.js" => Response::ok(JAVASCRIPT, COMMON.to_owned()),
            "/charts.js" => Response::ok(JAVASCRIPT, CHARTS.to_owned()),
            "/globe.js" => Response::ok(JAVASCRIPT, GLOBE.to_owned()),
            "/api/about" => json(Ok(about(&cli, public))),
            "/api/status" => status(database),
            "/api/history" => json(api::history(database, query)),
            "/api/tempcomp" => json(api::tempcomp(database, query)),
            "/api/tempcomp/fit" => json(api::tempcomp_fit(database, query)),
            "/api/overlay" => json(api::overlay(database, query)),
            "/api/sources" => json(api::sources(database)),
            "/api/events" => json(api::events(database, query)),
            "/api/keys" => json(api::keys(database, query)),
            "/api/distribution" => json(api::distribution(database, query)),
            "/api/traffic" => json(traffic::traffic(database, query)),
            "/api/health" => json(health::health(database, query)),
            "/api/clients" => json(health::clients(database, query, public)),
            "/api/gnss" => json(health::gnss(database, query)),
            "/api/sky" => json(health::sky(database, query)),
            "/api/skymask" => json(health::sky_mask(database, query)),
            "/api/satellite" => json(health::satellite(database, query)),
            "/api/appliances" => json(health::appliances(database, query)),
            "/api/appliance_sources" => json(health::appliance_sources(database, query)),
            "/metrics" => match metrics::metrics(database) {
                Ok(text) => Response::ok(PROMETHEUS, text),
                Err(e) => Response {
                    status: UNAVAILABLE,
                    kind: "text/plain; charset=utf-8",
                    body: format!("{e:#}\n"),
                },
            },
            "/healthz" => {
                let (ok, body) = metrics::healthz(database);
                Response {
                    status: if ok { "200 OK" } else { UNAVAILABLE },
                    kind: JSON,
                    body: body.to_string(),
                }
            }
            _ => Response::not_found(),
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::CHARTS;
    use super::COMMON;
    use super::INLINED;
    use super::KIOSK;
    use super::STYLE;
    use super::api;
    use super::inlined;
    use super::json;
    use super::status;
    use std::path::Path;

    /// The kiosk is served whole: every file it would ask this server
    /// for is in it, and nothing an inlined file says ends its element
    /// early.
    #[test]
    fn the_kiosk_is_served_with_its_files_inlined() {
        let served = inlined(KIOSK);
        for (tag, element, text) in INLINED {
            assert!(KIOSK.contains(tag), "{tag} is not in kiosk.html");
            assert!(!served.contains(tag));
            assert!(!text.contains(&format!("</{element}")));
        }
        for text in [STYLE, COMMON, CHARTS] {
            assert!(served.contains(text));
        }
    }

    /// A request refused is a 400, and a database that is not there is
    /// said in a 200, both with why in the body.
    #[test]
    fn a_refused_request_is_a_400() {
        let nowhere = Path::new("/nonexistent/chronymon.sqlite");
        let refused = json(api::history(nowhere, "columns=skew,skew"));
        assert_eq!(refused.status, "400 Bad Request");
        assert!(refused.body.contains("skew is in columns= twice"));
        let missing = json(api::history(nowhere, "columns=skew"));
        assert_eq!(missing.status, "200 OK");
        assert!(missing.body.contains("no database"));
    }

    /// Every status answer names this run of the server, a failed one
    /// too, the same each time.
    #[test]
    fn a_status_answer_names_the_server_run() {
        let nowhere = Path::new("/nonexistent/chronymon.sqlite");
        let instance = |body: &str| -> String {
            let value: serde_json::Value = serde_json::from_str(body).expect("JSON");
            value["instance"].as_str().expect("an instance").to_owned()
        };
        let first = status(nowhere);
        assert_eq!(first.status, "200 OK");
        assert!(first.body.contains("no database"));
        assert_eq!(instance(&first.body).len(), 16);
        assert_eq!(instance(&status(nowhere).body), instance(&first.body));
    }
}
