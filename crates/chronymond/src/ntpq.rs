//! A `CenterClick` appliance's NTP sources, from its NTP Details page
//! (`/ntp`): its ntpd's peer table as `ntpq -p` prints it, in the
//! page's first `<pre>`.
//!
//! ```text
//!      remote           refid      st t when poll reach   delay   offset   jitter
//! ===============================================================================
//! *GPSD(0)         .GPS.            7 l    9   16  377   0.0000 -32.9214  10.5644
//! +2001:db8:712:94:198:159:15
//!                  .TMNL.           1 u  263  256  377   9.7324  -0.0387   0.4986
//! ```
//!
//! A remote too long for its column has its line to itself, the rest
//! on the next.  `when` is seconds, or minutes, hours or days with `m`,
//! `h` or `d`, or `-` before any packet; delay, offset and jitter are
//! milliseconds (`ntpq(1)`).

use chronymon_log::writer::ApplianceSource;

/// The page's path.
pub(crate) const PATH: &str = "/ntp";
/// Seconds a millisecond.
const MILLI: f64 = 1e-3;

/// The sources in `page`, in the table's order; none without a table.
pub(crate) fn sources(page: &str) -> Vec<ApplianceSource> {
    let Some(table) = first_pre(page) else {
        return Vec::new();
    };
    let lines: Vec<String> = table.lines().map(unescape).collect();
    let Some(header) = lines
        .iter()
        .position(|l| l.contains("remote") && l.contains("refid"))
    else {
        return Vec::new();
    };
    let mut rows = lines[header + 1..]
        .iter()
        .skip_while(|l| l.starts_with('='))
        .take_while(|l| !l.trim().is_empty());
    let mut sources = Vec::new();
    while let Some(line) = rows.next() {
        let (tally, rest) = split_tally(line);
        let mut fields: Vec<&str> = rest.split_whitespace().collect();
        let continued;
        if fields.len() == 1 {
            // The remote alone: the rest is on the next line.
            let Some(next) = rows.next() else {
                break;
            };
            continued = next.clone();
            fields.extend(continued.split_whitespace());
        }
        if let Some(source) = source_of(tally, &fields) {
            sources.push(source);
        }
    }
    sources
}

/// The text of the page's first `<pre>`, case aside.
fn first_pre(page: &str) -> Option<&str> {
    let lower = page.to_ascii_lowercase();
    let open = lower.find("<pre")?;
    let start = open + lower[open..].find('>')? + 1;
    let end = start + lower[start..].find("</pre>")?;
    Some(&page[start..end])
}

fn unescape(line: &str) -> String {
    line.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

/// A row's tally, its first character, and the rest.
fn split_tally(line: &str) -> (String, &str) {
    let mut chars = line.chars();
    let tally = chars.next().map_or_else(String::new, |c| c.to_string());
    (tally, chars.as_str())
}

/// A row's fields, the remote first, as a source; none if they are not
/// a row's.
fn source_of(tally: String, fields: &[&str]) -> Option<ApplianceSource> {
    let [
        remote,
        refid,
        stratum,
        kind,
        when,
        poll,
        reach,
        delay,
        offset,
        jitter,
    ] = fields
    else {
        return None;
    };
    let millis = |v: &str| {
        v.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|v| v * MILLI)
    };
    Some(ApplianceSource {
        tally: if tally == " " { String::new() } else { tally },
        remote: (*remote).to_owned(),
        refid: (*refid).to_owned(),
        stratum: stratum.parse().ok(),
        kind: Some((*kind).to_owned()),
        since: seconds(when),
        poll: seconds(poll),
        reach: i64::from_str_radix(reach, 8).ok(),
        delay: millis(delay),
        offset: millis(offset),
        jitter: millis(jitter),
    })
}

/// `when` or `poll` as seconds: a number, or one with `m`, `h` or `d`;
/// none for `-`.
fn seconds(text: &str) -> Option<i64> {
    let (number, unit) = match text.char_indices().last()? {
        (i, 'm') => (&text[..i], 60),
        (i, 'h') => (&text[..i], 3600),
        (i, 'd') => (&text[..i], 86_400),
        _ => (text, 1),
    };
    number.parse::<i64>().ok().map(|n| n * unit)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape of an NTP390's NTP Details page, its addresses the
    /// documentation's, trimmed.
    const PAGE: &str = "<html><td><pre>     remote           refid      st t when poll reach   delay   offset   jitter
===============================================================================
xPPS(3)          .HOLD.           4 l    9   16  377   0.0000   0.0220   0.0004
oPPS(0)          .PPS.            0 l    2   16  377   0.0000  -0.0004   0.0006
*GPSD(0)         .GPS.            7 l    9   16  377   0.0000 -32.9214  10.5644
+192.0.2.10      .PSM.            1 u   91  256  377   0.2437  -0.0314   0.0806
 ntppool.time.nl .POOL.          16 p    -  256    0   0.0000   0.0000   0.0000
+2001:db8:712:94:198:159:15
                 .TMNL.           1 u  263  256  377   9.7324  -0.0387   0.4986
-198.51.100.154  .TMNL.           1 u   2m 1024   17   5.4508   1.7266   0.1100

associd=0 status=0118 leap_none, sync_pps, 1 event, no_sys_peer,
system peer:        127.127.22.0:123
</pre></td></html>";

    #[test]
    fn reads_the_peer_table_wrapped_rows_and_all() {
        let sources = sources(PAGE);
        assert_eq!(sources.len(), 7);
        let gpsd = &sources[2];
        assert_eq!(
            (
                gpsd.tally.as_str(),
                gpsd.remote.as_str(),
                gpsd.refid.as_str()
            ),
            ("*", "GPSD(0)", ".GPS.")
        );
        assert_eq!(
            (gpsd.stratum, gpsd.kind.as_deref(), gpsd.poll, gpsd.reach),
            (Some(7), Some("l"), Some(16), Some(255))
        );
        let near = |a: Option<f64>, b: f64| (a.expect("a value") - b).abs() < 1e-12;
        assert!(near(gpsd.offset, -0.032_921_4));
        assert!(near(gpsd.jitter, 0.010_564_4));
        let pool = &sources[4];
        assert_eq!(
            (pool.tally.as_str(), pool.since, pool.reach),
            ("", None, Some(0))
        );
        let wrapped = &sources[5];
        assert_eq!(
            (wrapped.remote.as_str(), wrapped.refid.as_str()),
            ("2001:db8:712:94:198:159:15", ".TMNL.")
        );
        assert!(near(wrapped.delay, 0.009_732_4));
        let last = &sources[6];
        assert_eq!(
            (last.tally.as_str(), last.since, last.poll, last.reach),
            ("-", Some(120), Some(1024), Some(15))
        );
    }

    #[test]
    fn finds_nothing_in_a_page_without_the_table() {
        assert!(sources("<html>no table</html>").is_empty());
        assert!(sources("<pre>nothing like it</pre>").is_empty());
    }

    #[test]
    fn reads_when_in_its_units() {
        assert_eq!(seconds("57"), Some(57));
        assert_eq!(seconds("17m"), Some(1020));
        assert_eq!(seconds("3h"), Some(10_800));
        assert_eq!(seconds("2d"), Some(172_800));
        assert_eq!(seconds("-"), None);
    }
}
