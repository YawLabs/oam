//! The HTTP/1.1 wire layer: reading request heads off a blocking socket,
//! header negotiation helpers, and response serialization.
//!
//! Deliberately small. The server only ever needs to read a request head,
//! skip a body it does not want, and write a response whose length is known
//! up front, so there is no chunked coding and no streaming.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// A request head larger than this is refused: nothing a package manager
/// sends comes near it, and an unbounded buffer would let a broken client
/// under test take the test process down instead of failing.
const MAX_HEAD: usize = 64 * 1024;

/// A parsed request line and header block.
#[derive(Debug, Clone)]
pub(crate) struct Head {
    pub(crate) method: String,
    /// The request target exactly as sent.
    pub(crate) target: String,
    /// `HTTP/1.0`: the connection closes after the response unless the
    /// client asked to keep it.
    pub(crate) http10: bool,
    /// Names lower-cased, values trimmed, in arrival order.
    pub(crate) headers: Vec<(String, String)>,
}

impl Head {
    /// Every value of header `name` joined with `", "` -- the combined value
    /// HTTP defines for a repeated list header -- or `None` when absent.
    pub(crate) fn header(&self, name: &str) -> Option<String> {
        let mut values = self
            .headers
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str());
        let first = values.next()?;
        Some(values.fold(first.to_owned(), |joined, value| joined + ", " + value))
    }

    /// Whether the client asked for the connection to close after this
    /// exchange (explicitly, or by speaking HTTP/1.0 without keep-alive).
    pub(crate) fn wants_close(&self) -> bool {
        let connection = self.header("connection").unwrap_or_default();
        let has = |token: &str| {
            connection
                .split(',')
                .any(|item| item.trim().eq_ignore_ascii_case(token))
        };
        has("close") || (self.http10 && !has("keep-alive"))
    }
}

/// What reading the next request head produced.
pub(crate) enum NextHead {
    Head(Head),
    /// The peer closed (or the socket failed) between requests or part-way
    /// through a head. Not an error worth answering: there is nobody left.
    Closed,
    /// Bytes arrived that are not an HTTP/1.x request head.
    Malformed(&'static str),
}

/// How often a blocked read or write wakes to look at the shutdown flag.
///
/// Closing a socket from another thread is not a portable way to unblock
/// one parked in `recv`: Windows leaves the read pending after a
/// `shutdown`. So every socket operation here times out on this short
/// period instead and re-checks the flag, which bounds how long dropping a
/// registry can wait on an idle keep-alive connection or on a client that
/// stopped reading.
const POLL: Duration = Duration::from_millis(25);

/// The most one `write` syscall may carry, so a large response always comes
/// back through the loop that checks the shutdown flag. See
/// [`Connection::write`] for why an unbounded write is not equivalent.
///
/// 64 KiB is the chunk size the write path was measured with: a client that
/// never reads parks the loop after ~384 KiB (the kernel's socket buffer) on
/// Windows, which is what makes the flag observable again. Smaller would also
/// work; this is the largest conventional chunk, so the syscall count stays
/// low for a normal small response.
const WRITE_CHUNK: usize = 64 * 1024;

/// Whether an I/O error only means "the poll period elapsed" (the kind
/// differs by platform) or "a signal arrived": try again.
fn is_retry(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
    )
}

/// A connection with the read-ahead buffer that keep-alive and pipelining
/// need: bytes past the current request stay for the next one.
pub(crate) struct Connection<'a> {
    stream: TcpStream,
    buffer: Vec<u8>,
    shutdown: &'a AtomicBool,
}

impl<'a> Connection<'a> {
    /// Wrap an accepted stream. `shutdown` is the registry's stop flag;
    /// once it is set every pending read and write gives up.
    pub(crate) fn new(stream: TcpStream, shutdown: &'a AtomicBool) -> std::io::Result<Self> {
        stream.set_read_timeout(Some(POLL))?;
        stream.set_write_timeout(Some(POLL))?;
        Ok(Self {
            stream,
            buffer: Vec::new(),
            shutdown,
        })
    }

    pub(crate) fn next_head(&mut self) -> NextHead {
        loop {
            if let Some(end) = find(&self.buffer, b"\r\n\r\n") {
                let head: Vec<u8> = self.buffer.drain(..end + 4).collect();
                return match parse_head(&head[..end]) {
                    Ok(head) => NextHead::Head(head),
                    Err(why) => NextHead::Malformed(why),
                };
            }
            if self.buffer.len() > MAX_HEAD {
                return NextHead::Malformed("request head too large");
            }
            if !self.fill() {
                return NextHead::Closed;
            }
        }
    }

    /// Read and throw away a request body of `length` bytes. Returns false
    /// if the peer went away first.
    pub(crate) fn discard_body(&mut self, length: usize) -> bool {
        let mut remaining = length;
        loop {
            let take = remaining.min(self.buffer.len());
            self.buffer.drain(..take);
            remaining -= take;
            if remaining == 0 {
                return true;
            }
            if !self.fill() {
                return false;
            }
        }
    }

    /// Pull more bytes into the buffer; false on end of stream, on error,
    /// or once the registry is shutting down.
    fn fill(&mut self) -> bool {
        let mut chunk = [0u8; 4096];
        loop {
            if self.shutdown.load(Ordering::SeqCst) {
                return false;
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => return false,
                Ok(read) => {
                    self.buffer.extend_from_slice(&chunk[..read]);
                    return true;
                }
                Err(error) if is_retry(&error) => {}
                Err(_) => return false,
            }
        }
    }

    /// Write `bytes`; false if the peer is gone or the registry is shutting
    /// down. A client that hangs up early is routine in tests, never a
    /// server error.
    ///
    /// Each call hands the kernel at most [`WRITE_CHUNK`] bytes, because an
    /// unbounded `write` is not equivalent here. A loopback socket accepts a
    /// whole response in ONE syscall -- measured on Windows: a single 16 MiB
    /// write returned all 16,777,216 bytes in ~4 ms -- so the loop never came
    /// round again to read the shutdown flag, and a registry dropped mid-write
    /// delivered its 16 MiB reply in full. Capping the syscall restores the
    /// property this comment claims: the write parks once the socket buffer
    /// fills, the loop resumes and sees the flag. That was a real failure, not
    /// a slow one: it made a dropped-registry test a coin flip on host buffer
    /// capacity (12/25 runs under load; 40/40 after this).
    pub(crate) fn write(&mut self, bytes: &[u8]) -> bool {
        let mut remaining = bytes;
        while !remaining.is_empty() {
            if self.shutdown.load(Ordering::SeqCst) {
                return false;
            }
            let take = remaining.len().min(WRITE_CHUNK);
            match self.stream.write(&remaining[..take]) {
                Ok(0) => return false,
                Ok(written) => remaining = &remaining[written..],
                Err(error) if is_retry(&error) => {}
                Err(_) => return false,
            }
        }
        true
    }

    /// Close after a complete response: send FIN, then read until the peer
    /// closes too (briefly). Closing a socket that still has unread request
    /// bytes makes the kernel answer with a reset, which can destroy a
    /// response the client has not read yet -- exactly the responses (400,
    /// 413, 501) whose requests were not fully consumed.
    pub(crate) fn close_gracefully(mut self) {
        let _ = self.stream.shutdown(Shutdown::Write);
        let _ = self
            .stream
            .set_read_timeout(Some(Duration::from_millis(250)));
        let mut sink = [0u8; 4096];
        let mut drained = 0usize;
        while drained < 1024 * 1024 {
            match self.stream.read(&mut sink) {
                Ok(0) | Err(_) => break,
                Ok(read) => drained += read,
            }
        }
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    /// Close at once, mid-response: the "connection dropped" fault.
    pub(crate) fn abort(self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_head(bytes: &[u8]) -> Result<Head, &'static str> {
    let text = std::str::from_utf8(bytes).map_err(|_| "request head is not UTF-8")?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("malformed request line");
    };
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err("malformed request method");
    }
    if target.is_empty() {
        return Err("empty request target");
    }
    let http10 = match version {
        "HTTP/1.1" => false,
        "HTTP/1.0" => true,
        _ => return Err("unsupported HTTP version"),
    };
    let mut headers = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err("header line without a colon");
        };
        if name.is_empty() || name.bytes().any(|b| b.is_ascii_whitespace()) {
            // Covers obsolete line folding too: a continuation line starts
            // with whitespace.
            return Err("malformed header name");
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
    }
    Ok(Head {
        method: method.to_owned(),
        target: target.to_owned(),
        http10,
        headers,
    })
}

/// The path of a request target, percent-decoded: query and fragment
/// dropped, and the scheme and authority of an absolute-form target (what a
/// client sends through a proxy) removed. `None` when the target has no
/// decodable path.
///
/// Decoding happens *before* the path is split into segments on purpose:
/// that is what makes `/@scope%2fname` and `/@scope/name` the same route.
pub(crate) fn decoded_path(target: &str) -> Option<String> {
    let target = target
        .split_once(['?', '#'])
        .map_or(target, |(path, _)| path);
    let path = match target.split_once("://") {
        Some((_, rest)) => &rest[rest.find('/')?..],
        None => target,
    };
    if !path.starts_with('/') {
        return None;
    }
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = path.get(index + 1..index + 3)?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// One element of a comma-separated header list with its `q` weight (1.0
/// when absent or unparsable, as a lenient server reads it).
fn weighted(list: &str) -> impl Iterator<Item = (String, f32)> + '_ {
    list.split(',').filter_map(|item| {
        let mut params = item.split(';');
        let value = params.next()?.trim().to_ascii_lowercase();
        if value.is_empty() {
            return None;
        }
        let quality = params
            .filter_map(|param| {
                let (key, q) = param.split_once('=')?;
                key.trim()
                    .eq_ignore_ascii_case("q")
                    .then(|| q.trim().parse::<f32>().ok())
                    .flatten()
            })
            .next()
            .unwrap_or(1.0);
        Some((value, quality))
    })
}

/// The media type of the abbreviated packument.
pub(crate) const INSTALL_V1: &str = "application/vnd.npm.install-v1+json";

/// Whether an `Accept` header prefers the abbreviated packument.
///
/// It does when it names the install-v1 type explicitly with a non-zero
/// weight that is at least the weight `application/json` gets (through its
/// own entry, `application/*` or `*/*`, most specific first). A wildcard
/// alone never selects the abbreviated form: a client that does not know the
/// format gets the full document, as on the public registry.
pub(crate) fn prefers_abbreviated(accept: Option<&str>) -> bool {
    let Some(accept) = accept else { return false };
    let ranges: Vec<(String, f32)> = weighted(accept).collect();
    let weight_of = |range: &str| {
        ranges
            .iter()
            .find(|(value, _)| value == range)
            .map(|&(_, quality)| quality)
    };
    let Some(abbreviated) = weight_of(INSTALL_V1) else {
        return false;
    };
    let full = weight_of("application/json")
        .or_else(|| weight_of("application/*"))
        .or_else(|| weight_of("*/*"))
        .unwrap_or(0.0);
    abbreviated > 0.0 && abbreviated >= full
}

/// Whether an `Accept-Encoding` header offers gzip: `gzip` (or its alias
/// `x-gzip`) with a non-zero weight, or failing an explicit entry, a
/// non-zero `*`. No header means no offer.
pub(crate) fn offers_gzip(accept_encoding: Option<&str>) -> bool {
    let Some(accept_encoding) = accept_encoding else {
        return false;
    };
    let codings: Vec<(String, f32)> = weighted(accept_encoding).collect();
    let weight_of = |coding: &str| {
        codings
            .iter()
            .find(|(value, _)| value == coding)
            .map(|&(_, quality)| quality)
    };
    weight_of("gzip")
        .or_else(|| weight_of("x-gzip"))
        .or_else(|| weight_of("*"))
        .is_some_and(|quality| quality > 0.0)
}

/// Whether an `If-None-Match` header matches `etag`, by the weak comparison
/// HTTP prescribes for it (`W/` prefixes ignored; `*` matches anything).
pub(crate) fn if_none_match(header: &str, etag: &str) -> bool {
    let opaque = |tag: &str| tag.trim().trim_start_matches("W/").to_owned();
    let wanted = opaque(etag);
    header
        .split(',')
        .any(|candidate| candidate.trim() == "*" || opaque(candidate) == wanted)
}

/// A complete response, ready to serialize.
#[derive(Debug, Clone)]
pub(crate) struct Response {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(&'static str, String)>,
    pub(crate) body: Arc<Vec<u8>>,
    /// Close the connection after this response.
    pub(crate) close: bool,
}

impl Response {
    pub(crate) fn new(status: u16, body: Arc<Vec<u8>>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body,
            close: false,
        }
    }

    /// A registry-style error: `{"error": "<message>"}` as JSON.
    pub(crate) fn error(status: u16, message: &str) -> Self {
        let body = serde_json::to_vec(&serde_json::json!({ "error": message }))
            .expect("a JSON object always serializes");
        Self::new(status, Arc::new(body)).header("content-type", "application/json")
    }

    pub(crate) fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    pub(crate) fn closing(mut self) -> Self {
        self.close = true;
        self
    }

    /// The status line and header block. `content-length` is always stated,
    /// except on a 304: that response has no body by definition, and the
    /// only length HTTP lets it state is that of the 200 it stands in for.
    pub(crate) fn head_bytes(&self) -> Vec<u8> {
        let mut head = format!("HTTP/1.1 {} {}\r\n", self.status, reason(self.status));
        for (name, value) in &self.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        if self.status != 304 {
            head.push_str(&format!("content-length: {}\r\n", self.body.len()));
        }
        if self.close {
            head.push_str("connection: close\r\n");
        }
        head.push_str("\r\n");
        head.into_bytes()
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Content Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "Unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NPM_ACCEPT: &str =
        "application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8, */*";

    #[test]
    fn accept_negotiation() {
        assert!(prefers_abbreviated(Some(NPM_ACCEPT)));
        assert!(prefers_abbreviated(Some(INSTALL_V1)));
        assert!(prefers_abbreviated(Some(
            "Application/VND.npm.install-v1+JSON"
        )));
        // Equal weights: the more specific format the client bothered to
        // name wins.
        assert!(prefers_abbreviated(Some(
            "application/json, application/vnd.npm.install-v1+json"
        )));

        assert!(!prefers_abbreviated(None));
        assert!(!prefers_abbreviated(Some("")));
        assert!(!prefers_abbreviated(Some("*/*")));
        assert!(!prefers_abbreviated(Some("application/json")));
        assert!(!prefers_abbreviated(Some(
            "application/json, application/vnd.npm.install-v1+json;q=0.5"
        )));
        assert!(!prefers_abbreviated(Some(
            "application/vnd.npm.install-v1+json;q=0, */*"
        )));
        // An explicit application/json entry outranks the wildcard's weight.
        assert!(prefers_abbreviated(Some(
            "application/vnd.npm.install-v1+json;q=0.9, application/json;q=0.5, */*"
        )));
        assert!(!prefers_abbreviated(Some(
            "application/vnd.npm.install-v1+json;q=0.9, */*"
        )));
    }

    #[test]
    fn gzip_offers() {
        assert!(offers_gzip(Some("gzip")));
        assert!(offers_gzip(Some("deflate, GZIP;q=0.5, br")));
        assert!(offers_gzip(Some("x-gzip")));
        assert!(offers_gzip(Some("*")));
        assert!(offers_gzip(Some("br, *;q=0.1")));

        assert!(!offers_gzip(None));
        assert!(!offers_gzip(Some("")));
        assert!(!offers_gzip(Some("identity")));
        assert!(!offers_gzip(Some("br, deflate")));
        assert!(!offers_gzip(Some("gzip;q=0")));
        assert!(!offers_gzip(Some("gzip;q=0, *")));
    }

    #[test]
    fn etag_comparison_is_weak() {
        assert!(if_none_match("\"abc\"", "\"abc\""));
        assert!(if_none_match("W/\"abc\"", "\"abc\""));
        assert!(if_none_match("\"abc\"", "W/\"abc\""));
        assert!(if_none_match("\"x\", W/\"abc\" , \"y\"", "W/\"abc\""));
        assert!(if_none_match("*", "\"abc\""));
        assert!(!if_none_match("\"abd\"", "\"abc\""));
        assert!(!if_none_match("", "\"abc\""));
    }

    #[test]
    fn paths_decode_before_routing() {
        assert_eq!(decoded_path("/left-pad").as_deref(), Some("/left-pad"));
        assert_eq!(decoded_path("/@a%2fb").as_deref(), Some("/@a/b"));
        assert_eq!(decoded_path("/@a%2Fb?write=true").as_deref(), Some("/@a/b"));
        assert_eq!(decoded_path("/%40a/b#frag").as_deref(), Some("/@a/b"));
        assert_eq!(
            decoded_path("http://127.0.0.1:4873/@a%2fb").as_deref(),
            Some("/@a/b")
        );
        assert_eq!(decoded_path("http://127.0.0.1:4873"), None);
        assert_eq!(decoded_path("*"), None);
        assert_eq!(decoded_path("/bad%2"), None);
        assert_eq!(decoded_path("/bad%zz"), None);
        assert_eq!(decoded_path("/bad%ff"), None);
    }

    #[test]
    fn head_parsing() {
        let head =
            parse_head(b"GET /x HTTP/1.1\r\nHost: a\r\nAccept: one\r\naccept:  two ").unwrap();
        assert_eq!(head.method, "GET");
        assert_eq!(head.target, "/x");
        assert_eq!(head.header("accept").as_deref(), Some("one, two"));
        assert_eq!(head.header("missing"), None);
        assert!(!head.wants_close());

        let closing = parse_head(b"GET / HTTP/1.1\r\nConnection: Keep-Alive, Close").unwrap();
        assert!(closing.wants_close());
        assert!(parse_head(b"GET / HTTP/1.0").unwrap().wants_close());
        assert!(
            !parse_head(b"GET / HTTP/1.0\r\nconnection: keep-alive")
                .unwrap()
                .wants_close()
        );

        for bad in [
            &b"GET /"[..],
            b"GET  / HTTP/1.1",
            b"get / HTTP/1.1",
            b"GET / HTTP/2.0",
            b"GET / HTTP/1.1\r\nno colon here",
            b"GET / HTTP/1.1\r\na: b\r\n folded",
            b"GET / HTTP/1.1\r\nbad name: x",
            b"\xff / HTTP/1.1",
        ] {
            assert!(
                parse_head(bad).is_err(),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn a_304_states_no_length_and_everything_else_does() {
        let not_modified = Response::new(304, Arc::new(Vec::new())).header("etag", "\"a\"");
        let head = String::from_utf8(not_modified.head_bytes()).unwrap();
        assert_eq!(head, "HTTP/1.1 304 Not Modified\r\netag: \"a\"\r\n\r\n");

        let error = Response::error(404, "Not found").closing();
        let head = String::from_utf8(error.head_bytes()).unwrap();
        assert_eq!(
            head,
            "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\n\
             content-length: 21\r\nconnection: close\r\n\r\n"
        );
        assert_eq!(error.body.as_slice(), br#"{"error":"Not found"}"#);
    }
}
