//! The little HTTP server the web view uses.
//!
//! Not a web framework and not trying to be: it accepts a connection,
//! hands the caller a path, and writes back a status and a body.  That
//! is the whole of what the web view needs, and an async runtime and a
//! routing crate would be a large dependency for it.
//!
//! A copy of smartclock's, by the same author, kept a crate of its own
//! so the limits below stay in one place.

use std::io::BufRead as _;
use std::io::BufReader;
use std::io::Read as _;
use std::io::Write as _;
use std::net::IpAddr;
use std::net::TcpListener;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;

/// The longest request line served.
///
/// A request line is a method, a path and a version.  Without a cap,
/// `read_line` grows a string until the client sends a newline, which
/// a hostile one never does: on a local network that is memory filling
/// at wire speed from a single connection.
const MAX_REQUEST: u64 = 8192;

/// How long a client may take to send its request, or to read its
/// answer, before it is dropped.
///
/// Without these a connection that sends nothing holds its thread for
/// as long as the process runs, and a client that never reads holds one
/// in `write`.  Both are one line of shell to arrange.
///
/// The request's is a deadline for the whole of it, not a timeout per
/// read.  A timeout per read restarts with every byte, so a client
/// sending one byte every few seconds held a thread for as long as it
/// liked, and thirty-two of them held all of them.
const REQUEST_DEADLINE: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// The most header bytes read, the request line's included, and the
/// most header lines: past either, the rest is not read.
const MAX_HEADERS: u64 = 16384;
const MAX_HEADER_LINES: usize = 64;

/// What the server knows of a request: its target, path and query, and
/// who sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The path, with any query string.
    pub target: String,
    /// The address the connection came from: a reverse proxy's, where
    /// one is in front.
    pub peer: Option<IpAddr>,
    /// The client a reverse proxy says it forwards for, as the last
    /// entry of `X-Forwarded-For`, or `X-Real-IP`, or `Forwarded`'s
    /// last `for=`, unparsed: the entry the nearest proxy wrote.  None
    /// where no such header came.
    pub forwarded_for: Option<String>,
}

/// How many requests may be in flight at once.
///
/// Each takes a thread.  A page load and a poll are short, so this is
/// about surviving a flood rather than about throughput; past it,
/// clients are told the server is busy instead of the machine being
/// taken down.
const MAX_INFLIGHT: usize = 32;

/// Why the server could not start.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    /// The address could not be bound: taken, not this host's, or not
    /// permitted.
    #[error("binding {listen}: {source}")]
    Bind {
        /// The address asked for.
        listen: String,
        /// What the bind said.
        #[source]
        source: std::io::Error,
    },
}

/// What the caller wants sent back.
#[derive(Debug)]
pub struct Response {
    /// The status line, such as `200 OK`.
    pub status: &'static str,
    /// The media type, including any charset.
    pub kind: &'static str,
    /// The body.  Sent as bytes; `Content-Length` counts bytes, not
    /// characters, which is why this is a String rather than a &str.
    pub body: String,
}

impl Response {
    /// A successful reply.
    pub fn ok(kind: &'static str, body: String) -> Self {
        Self {
            status: "200 OK",
            kind,
            body,
        }
    }

    /// A request refused as malformed or too large, `body` saying why.
    pub fn bad_request(kind: &'static str, body: String) -> Self {
        Self {
            status: "400 Bad Request",
            kind,
            body,
        }
    }

    /// Nothing is served at that path.
    pub fn not_found() -> Self {
        Self {
            status: "404 Not Found",
            kind: "text/plain; charset=utf-8",
            body: "not found\n".to_owned(),
        }
    }
}

/// The `key=value` pairs of a query string, in order, each value
/// percent-decoded.  A pair with no `=` is skipped.
pub fn pairs(query: &str) -> impl Iterator<Item = (&str, String)> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (key, decode(value)))
}

/// The decoded value of the first `key=` in a query string.
pub fn value(query: &str, key: &str) -> Option<String> {
    pairs(query)
        .find(|(k, _)| *k == key)
        .map(|(_, value)| value)
}

/// Percent-decode one query-string value.
///
/// `URLSearchParams` writes a list's separator as `%2C`, so without
/// decoding the server is handed one column called
/// `frequency%2Cskew` and says, correctly, that it does not serve it.
///
/// Bytes rather than chars, because a percent escape encodes a byte and
/// a multi-byte character arrives as several of them.  Anything that
/// is not a well-formed escape is kept as written: a stray `%` in a
/// value is not worth refusing a request over.
fn decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                // A literal plus is `%2B`; a bare one is a space in
                // form encoding, and a space is not a column name.
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    None => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One connected client, counted for as long as this is held.
///
/// A guard rather than a decrement at the end of the thread, so a
/// panic while answering cannot leak a slot.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Serve `answer` on `listen` until the process ends.
///
/// `answer` is given the request, its path with any query string and
/// who sent it, and returns what to send.  It runs on its own thread per request, so it
/// may block; the timeouts above bound how long a client can make it
/// wait, not how long it may take.
pub fn serve<F>(listen: &str, answer: F) -> Result<(), ServeError>
where
    F: Fn(&Request) -> Response + Send + Sync + 'static,
{
    let listener = TcpListener::bind(listen).map_err(|source| ServeError::Bind {
        listen: listen.to_owned(),
        source,
    })?;
    let answer = Arc::new(answer);
    let inflight = Arc::new(AtomicUsize::new(0));

    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            // One client failing to connect is not a reason to stop
            // serving the others.
            Err(e) => {
                eprintln!("rejected a connection: {e}");
                continue;
            }
        };
        if inflight.load(Ordering::Relaxed) >= MAX_INFLIGHT {
            // Answered rather than dropped: a bare reset reads as the
            // server having died.
            let _ = write_response(
                &stream,
                &Response {
                    status: "503 Service Unavailable",
                    kind: "text/plain; charset=utf-8",
                    body: "busy\n".to_owned(),
                },
            );
            continue;
        }
        inflight.fetch_add(1, Ordering::Relaxed);
        let slot = Slot(Arc::clone(&inflight));
        let answer = Arc::clone(&answer);
        let spawned = thread::Builder::new()
            .name("chronymon-http".to_owned())
            .spawn(move || {
                let _slot = slot;
                handle(&stream, answer.as_ref());
            });
        if let Err(e) = spawned {
            eprintln!("could not serve a request: {e}");
        }
    }
    Ok(())
}

/// Read one request and write one answer.
fn handle<F>(stream: &TcpStream, answer: &F)
where
    F: Fn(&Request) -> Response,
{
    handle_within(stream, answer, REQUEST_DEADLINE);
}

/// As [`handle`], with the whole request due within `deadline`.
fn handle_within<F>(stream: &TcpStream, answer: &F, deadline: Duration)
where
    F: Fn(&Request) -> Response,
{
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));

    let mut reader = BufReader::new(Deadline {
        stream,
        until: Instant::now() + deadline,
    });
    let mut line = String::new();
    // Capped, so a line that never ends costs 8 KiB rather than the
    // machine.
    let read = match (&mut reader).take(MAX_REQUEST + 1).read_line(&mut line) {
        Ok(0) | Err(_) => return,
        Ok(read) => read,
    };
    if read as u64 > MAX_REQUEST {
        let _ = write_response(
            stream,
            &Response {
                status: "431 Request Header Fields Too Large",
                kind: "text/plain; charset=utf-8",
                body: "request line too long\n".to_owned(),
            },
        );
        return;
    }

    // "GET /api/status HTTP/1.1".  Of the rest, only who a proxy
    // forwards for; the server reads no body.
    let target = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
    let mut headers = Vec::new();
    let mut header = String::new();
    let mut limited = (&mut reader).take(MAX_HEADERS.saturating_sub(read as u64));
    while headers.len() < MAX_HEADER_LINES {
        header.clear();
        match limited.read_line(&mut header) {
            Ok(0) | Err(_) => break,
            Ok(_) if header.trim().is_empty() => break,
            Ok(_) => headers.push(header.trim_end().to_owned()),
        }
    }
    let request = Request {
        target,
        peer: stream.peer_addr().ok().map(|a| a.ip()),
        forwarded_for: forwarded_for(&headers),
    };
    let _ = write_response(stream, &answer(&request));
}

/// The client the nearest reverse proxy says it forwards for, from
/// `headers`: the last entry of `X-Forwarded-For` (a client can put
/// what it likes before it, but not after the proxy's), else
/// `X-Real-IP`, else `Forwarded`'s last `for=`.
fn forwarded_for(headers: &[String]) -> Option<String> {
    let named = |name: &str| {
        headers.iter().rev().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
    };
    let last = |list: String| list.rsplit(',').next().map(|v| v.trim().to_owned());
    named("x-forwarded-for")
        .and_then(last)
        .or_else(|| named("x-real-ip"))
        .or_else(|| {
            let forwarded = named("forwarded")?;
            forwarded.split([',', ';']).rev().find_map(|part| {
                let (key, value) = part.split_once('=')?;
                key.trim()
                    .eq_ignore_ascii_case("for")
                    .then(|| value.trim().trim_matches('"').to_owned())
            })
        })
        .filter(|v| !v.is_empty())
}

/// A stream that stops reading at a fixed moment, however the bytes
/// trickle in.
struct Deadline<'a> {
    stream: &'a TcpStream,
    until: Instant,
}

impl std::io::Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        let mut stream = self.stream;
        stream.read(buf)
    }
}

fn write_response(mut stream: &TcpStream, response: &Response) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {}\r\n\
         Content-Type: {}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n{}",
        response.status,
        response.kind,
        response.body.len(),
        response.body
    )
}

#[cfg(test)]
mod tests {
    use super::decode;
    use super::pairs;
    use super::value;

    /// What a browser actually sends for a list: `URLSearchParams`
    /// encodes the separator.
    #[test]
    fn a_percent_encoded_list_decodes() {
        assert_eq!(decode("frequency%2Cskew"), "frequency,skew");
    }

    #[test]
    fn a_plus_is_a_space_and_a_percent_2b_is_a_plus() {
        assert_eq!(decode("one+two"), "one two");
        assert_eq!(decode("one%2Btwo"), "one+two");
    }

    /// A malformed escape is kept rather than refused.  A stray percent
    /// in a value is not worth failing a request over, and the column
    /// check downstream rejects anything that is not a real column
    /// anyway.
    #[test]
    fn a_broken_escape_survives() {
        assert_eq!(decode("100%"), "100%");
        assert_eq!(decode("%zz"), "%zz");
        assert_eq!(decode("%2"), "%2");
    }

    #[test]
    fn multibyte_characters_survive_the_round_trip() {
        assert_eq!(decode("%C2%B5s"), "\u{b5}s");
    }

    #[test]
    fn pairs_are_split_and_decoded_and_the_first_value_wins() {
        let query = "source=192.0.2.1&columns=a%2Cb&bare&source=other";
        assert_eq!(value(query, "source").as_deref(), Some("192.0.2.1"));
        assert_eq!(value(query, "columns").as_deref(), Some("a,b"));
        assert_eq!(value(query, "missing"), None);
        assert_eq!(pairs(query).count(), 3);
    }

    use super::Request;
    use super::Response;
    use super::forwarded_for;
    use super::handle_within;
    use std::io::Read as _;
    use std::io::Write as _;
    use std::net::TcpListener;
    use std::net::TcpStream;
    use std::time::Duration;
    use std::time::Instant;

    #[test]
    fn a_request_that_trickles_in_is_cut_off_at_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("an address");
        // A byte every 200 ms for four seconds: each read succeeds
        // well inside any per-read timeout.
        let client = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(address).expect("connect");
            for _ in 0..20 {
                if stream.write_all(b"G").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        let (server, _) = listener.accept().expect("accept");
        let started = Instant::now();
        handle_within(
            &server,
            &|_: &Request| Response::not_found(),
            Duration::from_secs(1),
        );
        let took = started.elapsed();
        drop(server);
        let _ = client.join();
        assert!(took < Duration::from_secs(2), "held for {took:?}");
    }

    fn headers(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|&l| l.to_owned()).collect()
    }

    #[test]
    fn the_nearest_proxy_names_the_client() {
        assert_eq!(
            forwarded_for(&headers(&[
                "Host: x",
                "X-Forwarded-For: 1.2.3.4, 203.0.113.9"
            ])),
            Some("203.0.113.9".to_owned())
        );
        assert_eq!(
            forwarded_for(&headers(&["x-real-ip: 2001:db8::1"])),
            Some("2001:db8::1".to_owned())
        );
        assert_eq!(
            forwarded_for(&headers(&[
                r#"Forwarded: for=192.0.2.60;proto=http, for="[2001:db8::7]:4711""#
            ])),
            Some("[2001:db8::7]:4711".to_owned())
        );
        assert_eq!(forwarded_for(&headers(&["Host: x"])), None);
    }

    #[test]
    fn a_request_says_its_target_and_who_sent_it() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("an address");
        let client = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(address).expect("connect");
            stream
                .write_all(b"GET /api/sky?x=1 HTTP/1.1\r\nHost: h\r\nX-Forwarded-For: 198.51.100.4\r\n\r\n")
                .expect("write");
            let mut answer = String::new();
            let _ = stream.read_to_string(&mut answer);
            answer
        });
        let (server, _) = listener.accept().expect("accept");
        let seen = std::sync::Mutex::new(None);
        handle_within(
            &server,
            &|request: &Request| {
                *seen.lock().expect("lock") = Some(request.clone());
                Response::not_found()
            },
            Duration::from_secs(5),
        );
        drop(server);
        assert!(client.join().expect("client").starts_with("HTTP/1.1 404"));
        let request = seen.into_inner().expect("lock").expect("answered");
        assert_eq!(request.target, "/api/sky?x=1");
        assert_eq!(request.peer, Some("127.0.0.1".parse().expect("an address")));
        assert_eq!(request.forwarded_for.as_deref(), Some("198.51.100.4"));
    }
}
