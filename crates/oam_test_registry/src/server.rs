//! The running registry: listeners, routing, opt-in behaviours, and the
//! request log.
//!
//! Follows the conventions of the loopback servers already in the workspace's
//! test suites: blocking `std::net` sockets bound to `127.0.0.1:0`, one
//! thread per connection, nothing async. Unlike those one-shot helpers it
//! shuts down cleanly when dropped, so a test binary that starts hundreds of
//! registries does not accumulate threads and ports.

use std::io::Write as _;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use sha1::{Digest as _, Sha1};

use crate::error::RegistryError;
use crate::http::{self, Connection, Head, NextHead, Response};
use crate::universe::{Missing, PackageVersion, Universe, tarball_path};

/// A request body larger than this is refused with 413. The registry has no
/// endpoint that takes a body; this only bounds how much it will skip to
/// keep a connection in sync.
const MAX_REQUEST_BODY: usize = 1024 * 1024;

/// What a request asks for, as the registry routes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestKind {
    /// `GET /<name>`: the packument of a package.
    Packument {
        /// The package, with a scoped name in its `@scope/name` form however
        /// the request spelled the slash.
        name: String,
    },
    /// `GET /<name>/<spec>`: the document of one version, by exact version
    /// or dist-tag.
    Manifest {
        /// The package.
        name: String,
        /// The version or dist-tag requested.
        spec: String,
    },
    /// `GET /<name>/-/<file>-<version>.tgz`: a tarball.
    Tarball {
        /// The package.
        name: String,
        /// The version the file name states.
        version: String,
    },
    /// Anything else. Always answered 404.
    Other,
}

impl RequestKind {
    fn package(&self) -> Option<&str> {
        match self {
            Self::Packument { name } | Self::Manifest { name, .. } | Self::Tarball { name, .. } => {
                Some(name)
            }
            Self::Other => None,
        }
    }

    /// Route a request target. Unknown packages still classify: whether the
    /// package exists is decided later, so the log and the [`Route`]s see a
    /// packument request for a missing package as what it is.
    fn classify(target: &str) -> Self {
        let Some(path) = http::decoded_path(target) else {
            return Self::Other;
        };
        let segments: Vec<&str> = path[1..].split('/').collect();
        if segments.iter().any(|segment| segment.is_empty()) {
            return Self::Other;
        }
        let (name, rest) = if segments[0].starts_with('@') {
            match segments.get(1) {
                Some(bare) => (format!("{}/{bare}", segments[0]), &segments[2..]),
                None => return Self::Other,
            }
        } else {
            (segments[0].to_owned(), &segments[1..])
        };
        match rest {
            [] => Self::Packument { name },
            [spec] => Self::Manifest {
                spec: (*spec).to_owned(),
                name,
            },
            ["-", file] => {
                let unscoped = name.rsplit('/').next().unwrap_or(&name);
                let version = file
                    .strip_prefix(unscoped)
                    .and_then(|rest| rest.strip_prefix('-'))
                    .and_then(|rest| rest.strip_suffix(".tgz"));
                match version {
                    Some(version) if !version.is_empty() => Self::Tarball {
                        version: version.to_owned(),
                        name,
                    },
                    _ => Self::Other,
                }
            }
            _ => Self::Other,
        }
    }
}

/// A selector for requests: which ones a behaviour applies to, or which ones
/// a log query counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// Every request, including ones the registry cannot route.
    All,
    /// Every packument request.
    Packuments,
    /// Every tarball request.
    Tarballs,
    /// Every request about one package: its packument, its version
    /// documents and its tarballs.
    Package(String),
    /// The packument of one package.
    Packument(String),
    /// The tarball of one version of one package.
    Tarball {
        /// The package.
        name: String,
        /// The version.
        version: String,
    },
    /// Every request about a package in one scope, given as `@scope` (the
    /// `@` is optional).
    Scope(String),
}

impl Route {
    /// Every request about package `name`.
    pub fn package(name: impl Into<String>) -> Self {
        Self::Package(name.into())
    }

    /// The packument of package `name`.
    pub fn packument(name: impl Into<String>) -> Self {
        Self::Packument(name.into())
    }

    /// The tarball of `name@version`.
    pub fn tarball(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self::Tarball {
            name: name.into(),
            version: version.into(),
        }
    }

    /// Every request about a package in `scope` (`"@acme"` or `"acme"`).
    pub fn scope(scope: impl Into<String>) -> Self {
        Self::Scope(scope.into())
    }

    /// Whether this route selects a request of kind `kind`.
    pub fn matches(&self, kind: &RequestKind) -> bool {
        match self {
            Self::All => true,
            Self::Packuments => matches!(kind, RequestKind::Packument { .. }),
            Self::Tarballs => matches!(kind, RequestKind::Tarball { .. }),
            Self::Package(name) => kind.package() == Some(name.as_str()),
            Self::Packument(name) => {
                matches!(kind, RequestKind::Packument { name: requested } if requested == name)
            }
            Self::Tarball { name, version } => matches!(
                kind,
                RequestKind::Tarball { name: n, version: v } if n == name && v == version
            ),
            Self::Scope(scope) => {
                let scope = scope.trim_start_matches('@');
                kind.package()
                    .and_then(|name| name.strip_prefix('@'))
                    .and_then(|name| name.split_once('/'))
                    .is_some_and(|(requested, _)| requested == scope)
            }
        }
    }
}

/// A failure the registry can be told to produce instead of (or on top of)
/// its normal answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Answer `500 Internal Server Error`.
    ServerError,
    /// Answer `429 Too Many Requests` with this `Retry-After`, in seconds.
    RateLimited {
        /// The value of the `Retry-After` header.
        retry_after_secs: u64,
    },
    /// Send the head of the normal response -- with its full
    /// `Content-Length` -- and the first half of the body, then drop the
    /// connection. A response with no body is dropped before anything is
    /// sent.
    DropMidBody,
    /// Wait this long, then answer normally.
    Slow(Duration),
}

/// Which of the registry's two listeners a request arrived on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The registry proper, at [`Registry::url`].
    Registry,
    /// The second origin that only serves tarballs, at
    /// [`Registry::tarball_host_url`]; see [`Behaviors::redirect_tarballs`].
    TarballHost,
}

/// The opt-in behaviours of a registry. All are off by default: a plain
/// registry serves identity-encoded documents with no validators, asks for
/// no credentials, never fails and never redirects.
///
/// Each behaviour takes the [`Route`] it applies to, so it can be switched
/// on for everything ([`Route::All`]), one scope, one package, or one
/// document.
#[derive(Debug, Clone, Default)]
pub struct Behaviors {
    gzip: Vec<Route>,
    etag: Vec<Route>,
    tokens: Vec<(Route, String)>,
    redirects: Vec<Route>,
    faults: Vec<PendingFault>,
}

#[derive(Debug, Clone)]
struct PendingFault {
    route: Route,
    fault: Fault,
    remaining: usize,
}

impl Behaviors {
    /// No behaviours: the plain registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Gzip-encode JSON documents on `route` -- but only for a request whose
    /// `Accept-Encoding` offers gzip; any other request still gets identity.
    ///
    /// Tarballs are never encoded, whatever the route and whatever the
    /// request offers: the public registries serve them identity-encoded,
    /// and oam's installer relies on a tarball's bytes on the wire being the
    /// bytes its integrity was computed over.
    pub fn gzip(mut self, route: Route) -> Self {
        self.gzip.push(route);
        self
    }

    /// Send an `ETag` on successful responses on `route`, and answer `304
    /// Not Modified` to a request whose `If-None-Match` names the current
    /// one. A packument's ETag is weak and changes whenever the document
    /// does (the full and abbreviated forms have different ones); a
    /// tarball's is its SHA-1.
    pub fn etag(mut self, route: Route) -> Self {
        self.etag.push(route);
        self
    }

    /// Require `Authorization: Bearer <token>` on `route`: a request without
    /// an `Authorization` header gets 401, one with any other credential
    /// gets 403. Use [`Route::All`] for a fully private registry or
    /// [`Route::scope`] for one private scope. When several rules select a
    /// request it must satisfy all of them.
    ///
    /// Credentials are checked on the registry origin only. The tarball host
    /// models a CDN that knows nothing about registry tokens.
    pub fn require_token(mut self, route: Route, token: impl Into<String>) -> Self {
        self.tokens.push((route, token.into()));
        self
    }

    /// Answer tarball requests on `route` with a `302` to the same path on
    /// the tarball host -- a second listener on its own port, hence a
    /// different origin, which a client must not forward its registry
    /// credentials to. Only tarball requests are ever redirected, so
    /// [`Route::All`] here means "all tarballs".
    pub fn redirect_tarballs(mut self, route: Route) -> Self {
        self.redirects.push(route);
        self
    }

    /// Apply `fault` to the next `count` requests on `route`, after which
    /// the route behaves normally again. Faults are consumed in the order
    /// they were injected: a request takes the first pending fault whose
    /// route selects it. More can be injected while the server runs with
    /// [`Registry::inject`].
    pub fn inject(mut self, route: Route, fault: Fault, count: usize) -> Self {
        self.push_fault(route, fault, count);
        self
    }

    fn push_fault(&mut self, route: Route, fault: Fault, count: usize) {
        self.faults.push(PendingFault {
            route,
            fault,
            remaining: count,
        });
    }

    fn take_fault(&mut self, kind: &RequestKind) -> Option<Fault> {
        let pending = self
            .faults
            .iter_mut()
            .find(|pending| pending.remaining > 0 && pending.route.matches(kind))?;
        pending.remaining -= 1;
        Some(pending.fault)
    }

    fn selects(routes: &[Route], kind: &RequestKind) -> bool {
        routes.iter().any(|route| route.matches(kind))
    }
}

/// One request the registry received, as recorded in its log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedRequest {
    /// The listener the request arrived on.
    pub origin: Origin,
    /// The request method, as sent.
    pub method: String,
    /// The request target, exactly as sent (percent-encoding and query
    /// string intact).
    pub path: String,
    /// How the registry routed it.
    pub kind: RequestKind,
    /// The status of the response the registry chose. For
    /// [`Fault::DropMidBody`] this is the status of the response that was
    /// cut short.
    pub status: u16,
    /// The injected fault this request consumed, if any.
    pub fault: Option<Fault>,
    headers: Vec<(String, String)>,
}

impl RecordedRequest {
    /// The value of request header `name` (lower-case), or `None` if it was
    /// not sent. A header sent more than once reads as its values joined
    /// with `", "`.
    pub fn header(&self, name: &str) -> Option<String> {
        let mut values = self
            .headers
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str());
        let first = values.next()?;
        Some(values.fold(first.to_owned(), |joined, value| joined + ", " + value))
    }

    /// The `Accept` header.
    pub fn accept(&self) -> Option<String> {
        self.header("accept")
    }

    /// The `Accept-Encoding` header.
    pub fn accept_encoding(&self) -> Option<String> {
        self.header("accept-encoding")
    }

    /// The `Authorization` header, verbatim.
    pub fn authorization(&self) -> Option<String> {
        self.header("authorization")
    }

    /// Whether any `Authorization` header was sent -- the assertion for
    /// "credentials did not leak to this origin".
    pub fn has_authorization(&self) -> bool {
        self.authorization().is_some()
    }

    /// The token of an `Authorization: Bearer <token>` header.
    pub fn bearer_token(&self) -> Option<String> {
        bearer_token(self.authorization().as_deref()).map(str::to_owned)
    }

    /// The `If-None-Match` header.
    pub fn if_none_match(&self) -> Option<String> {
        self.header("if-none-match")
    }

    /// The `User-Agent` header.
    pub fn user_agent(&self) -> Option<String> {
        self.header("user-agent")
    }
}

fn bearer_token(authorization: Option<&str>) -> Option<&str> {
    let (scheme, token) = authorization?.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

struct State {
    universe: Universe,
    behaviors: Behaviors,
    log: Vec<RecordedRequest>,
}

struct Shared {
    state: Mutex<State>,
    /// Set once by `Drop`. Accept loops, connection I/O and slow-fault
    /// sleeps all poll it, so nothing needs to be unblocked from outside.
    shutdown: AtomicBool,
    registry_addr: SocketAddr,
    tarball_addr: SocketAddr,
}

/// Lock a mutex, ignoring poisoning: the guarded data stays consistent
/// across a panic here (every critical section is a few field updates), and
/// a second panic from a poisoned lock would only bury the first.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How a planned response is put on the wire.
enum Delivery {
    Whole,
    After(Duration),
    Truncated,
}

impl Shared {
    fn url(&self, origin: Origin) -> String {
        let addr = match origin {
            Origin::Registry => self.registry_addr,
            Origin::TarballHost => self.tarball_addr,
        };
        format!("http://{addr}")
    }

    /// Decide the response to a request and record the request, atomically:
    /// the log is in the order responses were decided, which for a client
    /// that waits for each answer is the order requests arrived.
    ///
    /// `refusal` is set when the request's framing already ruled it out
    /// (unsupported or oversized body); it is still logged.
    fn plan(
        &self,
        origin: Origin,
        head: &Head,
        refusal: Option<(u16, &'static str)>,
    ) -> (Response, Delivery) {
        let kind = RequestKind::classify(&head.target);
        let mut state = lock(&self.state);
        let (response, fault) = match refusal {
            Some((status, message)) => (Response::error(status, message).closing(), None),
            None => {
                let fault = state.behaviors.take_fault(&kind);
                let response = match fault {
                    Some(Fault::ServerError) => Response::error(500, "internal server error"),
                    Some(Fault::RateLimited { retry_after_secs }) => {
                        Response::error(429, "rate limited")
                            .header("retry-after", retry_after_secs.to_string())
                    }
                    Some(Fault::DropMidBody | Fault::Slow(_)) | None => {
                        self.respond(&state, origin, head, &kind)
                    }
                };
                (response, fault)
            }
        };
        state.log.push(RecordedRequest {
            origin,
            method: head.method.clone(),
            path: head.target.clone(),
            kind,
            status: response.status,
            fault,
            headers: head.headers.clone(),
        });
        let delivery = match fault {
            Some(Fault::DropMidBody) => Delivery::Truncated,
            Some(Fault::Slow(delay)) => Delivery::After(delay),
            _ => Delivery::Whole,
        };
        (response, delivery)
    }

    /// The registry's normal answer to a request.
    fn respond(&self, state: &State, origin: Origin, head: &Head, kind: &RequestKind) -> Response {
        if head.method != "GET" {
            return Response::error(405, "method not allowed").header("allow", "GET");
        }
        if origin == Origin::Registry {
            let authorization = head.header("authorization");
            for (route, token) in &state.behaviors.tokens {
                if !route.matches(kind) {
                    continue;
                }
                if authorization.is_none() {
                    return Response::error(401, "authentication required")
                        .header("www-authenticate", "Bearer");
                }
                if bearer_token(authorization.as_deref()) != Some(token.as_str()) {
                    return Response::error(403, "forbidden");
                }
            }
        }
        let base_url = self.url(Origin::Registry);
        match (origin, kind) {
            (Origin::Registry, RequestKind::Packument { name }) => {
                let abbreviated = http::prefers_abbreviated(head.header("accept").as_deref());
                match state.universe.packument(name, &base_url, abbreviated) {
                    Some(document) => {
                        let content_type = if abbreviated {
                            http::INSTALL_V1
                        } else {
                            "application/json"
                        };
                        json_document(state, head, kind, &document, content_type)
                    }
                    None => Response::error(404, "Not found"),
                }
            }
            (Origin::Registry, RequestKind::Manifest { name, spec }) => {
                match state.universe.version_manifest(name, spec, &base_url) {
                    Ok(document) => json_document(state, head, kind, &document, "application/json"),
                    Err(missing) => not_found(missing, spec),
                }
            }
            (_, RequestKind::Tarball { name, version }) => {
                let (bytes, shasum) = match state.universe.tarball_shared(name, version) {
                    Ok(found) => found,
                    Err(missing) => return not_found(missing, version),
                };
                if origin == Origin::Registry
                    && Behaviors::selects(&state.behaviors.redirects, kind)
                {
                    let location = format!(
                        "{}{}",
                        self.url(Origin::TarballHost),
                        tarball_path(name, version)
                    );
                    return Response::new(302, Arc::new(Vec::new())).header("location", location);
                }
                // No content-encoding, ever: see `Behaviors::gzip`.
                let response =
                    Response::new(200, bytes).header("content-type", "application/octet-stream");
                validated(state, head, kind, response, format!("\"{shasum}\""))
            }
            _ => Response::error(404, "Not found"),
        }
    }
}

fn not_found(missing: Missing, version: &str) -> Response {
    match missing {
        Missing::Package => Response::error(404, "Not found"),
        Missing::Version => Response::error(404, &format!("version not found: {version}")),
    }
}

/// A 200 for a JSON document, with the ETag and gzip behaviours applied.
fn json_document(
    state: &State,
    head: &Head,
    kind: &RequestKind,
    document: &serde_json::Value,
    content_type: &'static str,
) -> Response {
    let body = serde_json::to_vec(document).expect("a JSON value always serializes");
    // The validator is derived from the identity bytes and shared by both
    // encodings, which is what makes it weak.
    let digest: String = Sha1::digest(&body)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let etag = format!("W/\"{digest}\"");

    // Both request headers pick the representation, so both are in Vary.
    let mut response = Response::new(200, Arc::new(Vec::new()))
        .header("content-type", content_type)
        .header("vary", "accept, accept-encoding");
    if Behaviors::selects(&state.behaviors.gzip, kind)
        && http::offers_gzip(head.header("accept-encoding").as_deref())
    {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder
            .write_all(&body)
            .expect("writing to a Vec cannot fail");
        response.body = Arc::new(encoder.finish().expect("writing to a Vec cannot fail"));
        response = response.header("content-encoding", "gzip");
    } else {
        response.body = Arc::new(body);
    }
    validated(state, head, kind, response, etag)
}

/// Apply the ETag behaviour to a successful response: attach `etag`, or
/// replace the response with a 304 when the request already holds it.
fn validated(
    state: &State,
    head: &Head,
    kind: &RequestKind,
    response: Response,
    etag: String,
) -> Response {
    if !Behaviors::selects(&state.behaviors.etag, kind) {
        return response;
    }
    let current = head
        .header("if-none-match")
        .is_some_and(|header| http::if_none_match(&header, &etag));
    if current {
        let mut not_modified = Response::new(304, Arc::new(Vec::new())).header("etag", etag);
        // A 304 repeats the headers that describe how the stored response
        // may be reused.
        if let Some((name, value)) = response.headers.iter().find(|(name, _)| *name == "vary") {
            not_modified = not_modified.header(name, value.clone());
        }
        return not_modified;
    }
    response.header("etag", etag)
}

/// Serve one connection until the client closes it, asks for it to close, or
/// the registry shuts down.
fn serve_connection(shared: &Shared, origin: Origin, stream: TcpStream) {
    // Responses are written in one piece; without this, the tail of one can
    // sit behind Nagle's algorithm waiting for an ACK the peer is delaying.
    let _ = stream.set_nodelay(true);
    // A socket whose timeouts cannot be set could block past shutdown, so
    // it is not served at all.
    let Ok(mut connection) = Connection::new(stream, &shared.shutdown) else {
        return;
    };
    loop {
        let head = match connection.next_head() {
            NextHead::Head(head) => head,
            NextHead::Closed => return connection.abort(),
            NextHead::Malformed(why) => {
                // Not logged: there is no parsed request to record.
                let response = Response::error(400, why).closing();
                connection.write(&[response.head_bytes(), response.body.to_vec()].concat());
                return connection.close_gracefully();
            }
        };

        // Work out how the request body is framed before answering, so the
        // next request on the connection starts where this one ends.
        let mut refusal = None;
        let mut body_length = 0usize;
        if head.header("transfer-encoding").is_some() {
            refusal = Some((501, "transfer-encoding request bodies are not supported"));
        } else if let Some(length) = head.header("content-length") {
            match length.parse::<usize>() {
                Ok(length) if length <= MAX_REQUEST_BODY => body_length = length,
                Ok(_) => refusal = Some((413, "request body too large")),
                Err(_) => refusal = Some((400, "malformed content-length")),
            }
        }
        if refusal.is_none() && !connection.discard_body(body_length) {
            return connection.abort();
        }

        let (mut response, delivery) = shared.plan(origin, &head, refusal);
        response.close |= head.wants_close();
        let head_bytes = response.head_bytes();
        match delivery {
            Delivery::Truncated => {
                if !response.body.is_empty() {
                    let half = &response.body[..response.body.len() / 2];
                    connection.write(&[head_bytes.as_slice(), half].concat());
                }
                return connection.abort();
            }
            Delivery::After(delay) => {
                if !sleep_unless_shutdown(shared, delay) {
                    return connection.abort();
                }
            }
            Delivery::Whole => {}
        }
        // The body of a 304 is empty by construction.
        let sent = connection.write(&[head_bytes.as_slice(), response.body.as_slice()].concat());
        if !sent {
            return connection.abort();
        }
        if response.close {
            return connection.close_gracefully();
        }
    }
}

/// Sleep for `delay` in short slices so a registry dropped mid-fault does
/// not hold its shutdown hostage. Returns false if shutdown interrupted it.
fn sleep_unless_shutdown(shared: &Shared, delay: Duration) -> bool {
    const SLICE: Duration = Duration::from_millis(10);
    let mut remaining = delay;
    while !remaining.is_zero() {
        if shared.shutdown.load(Ordering::SeqCst) {
            return false;
        }
        let step = remaining.min(SLICE);
        std::thread::sleep(step);
        remaining -= step;
    }
    !shared.shutdown.load(Ordering::SeqCst)
}

fn accept_loop(shared: Arc<Shared>, listener: TcpListener, origin: Origin) {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    for incoming in listener.incoming() {
        if shared.shutdown.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = incoming else {
            // A connection that died in the accept queue. Yield so a
            // persistent failure cannot spin a core.
            std::thread::sleep(Duration::from_millis(1));
            continue;
        };
        workers.retain(|worker| !worker.is_finished());
        let shared_for_worker = Arc::clone(&shared);
        workers.push(std::thread::spawn(move || {
            serve_connection(&shared_for_worker, origin, stream);
        }));
    }
    drop(listener);
    // Every worker polls the shutdown flag, so each returns within one poll
    // period of it being set.
    for worker in workers {
        let _ = worker.join();
    }
}

/// A fake npm registry listening on loopback.
///
/// It owns two listeners: the registry itself ([`url`](Self::url)) and a
/// tarball host on another port ([`tarball_host_url`](Self::tarball_host_url))
/// that serves the same tarballs and nothing else, as the target of
/// [`Behaviors::redirect_tarballs`]. Dropping the registry closes both, ends
/// every open connection and joins every thread it started.
///
/// ```
/// use oam_test_registry::{PackageVersion, Registry, Universe};
///
/// let mut universe = Universe::new();
/// universe.publish("left-pad", PackageVersion::new("1.3.0")).unwrap();
/// let registry = Registry::start(universe).unwrap();
///
/// // Point the client under test at `registry.url()`, then assert on what
/// // it asked for:
/// assert!(registry.url().starts_with("http://127.0.0.1:"));
/// assert_eq!(registry.packument_fetches("left-pad"), 0);
/// ```
pub struct Registry {
    shared: Arc<Shared>,
    acceptors: Vec<JoinHandle<()>>,
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry")
            .field("url", &self.url())
            .field("tarball_host_url", &self.tarball_host_url())
            .finish_non_exhaustive()
    }
}

impl Registry {
    /// Serve `universe` with no opt-in behaviours.
    pub fn start(universe: Universe) -> Result<Self, RegistryError> {
        Self::start_with(universe, Behaviors::new())
    }

    /// Serve `universe` with `behaviors`.
    pub fn start_with(universe: Universe, behaviors: Behaviors) -> Result<Self, RegistryError> {
        let registry_listener = TcpListener::bind("127.0.0.1:0")?;
        let tarball_listener = TcpListener::bind("127.0.0.1:0")?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                universe,
                behaviors,
                log: Vec::new(),
            }),
            shutdown: AtomicBool::new(false),
            registry_addr: registry_listener.local_addr()?,
            tarball_addr: tarball_listener.local_addr()?,
        });
        let acceptors = [
            (registry_listener, Origin::Registry),
            (tarball_listener, Origin::TarballHost),
        ]
        .into_iter()
        .map(|(listener, origin)| {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || accept_loop(shared, listener, origin))
        })
        .collect();
        Ok(Self { shared, acceptors })
    }

    /// The registry's base URL, `http://127.0.0.1:<port>` with no trailing
    /// slash: the value for a client's `registry` setting.
    pub fn url(&self) -> String {
        self.shared.url(Origin::Registry)
    }

    /// The registry's socket address.
    pub fn addr(&self) -> SocketAddr {
        self.shared.registry_addr
    }

    /// The base URL of the tarball host, a different origin from
    /// [`url`](Self::url).
    pub fn tarball_host_url(&self) -> String {
        self.shared.url(Origin::TarballHost)
    }

    /// The tarball host's socket address.
    pub fn tarball_host_addr(&self) -> SocketAddr {
        self.shared.tarball_addr
    }

    /// The URL the packument advertises as `dist.tarball` for
    /// `name@version` -- the value a lockfile's `resolved` holds. Purely
    /// textual: it does not check that the version exists, so it can also
    /// build the URL of a tarball that is expected to 404.
    pub fn tarball_url(&self, name: &str, version: &str) -> String {
        format!("{}{}", self.url(), tarball_path(name, version))
    }

    /// The `sha512-<base64>` integrity of the tarball of `name@version`.
    pub fn integrity(&self, name: &str, version: &str) -> Option<String> {
        self.read(|universe| universe.integrity(name, version).map(str::to_owned))
    }

    /// The hex SHA-1 of the tarball of `name@version`.
    pub fn shasum(&self, name: &str, version: &str) -> Option<String> {
        self.read(|universe| universe.shasum(name, version).map(str::to_owned))
    }

    /// The `.tgz` bytes of `name@version`.
    pub fn tarball(&self, name: &str, version: &str) -> Option<Vec<u8>> {
        self.read(|universe| universe.tarball(name, version).map(<[u8]>::to_vec))
    }

    fn read<R>(&self, read: impl FnOnce(&Universe) -> R) -> R {
        read(&lock(&self.shared.state).universe)
    }

    /// Publish a version while the server runs; the next packument request
    /// sees it. See [`Universe::publish`].
    pub fn publish(&self, name: &str, version: PackageVersion) -> Result<(), RegistryError> {
        self.update(|universe| universe.publish(name, version).map(|_| ()))
    }

    /// Create or move a dist-tag while the server runs. See
    /// [`Universe::set_dist_tag`].
    pub fn set_dist_tag(&self, name: &str, tag: &str, version: &str) -> Result<(), RegistryError> {
        self.update(|universe| universe.set_dist_tag(name, tag, version).map(|_| ()))
    }

    /// Run any mutation against the live universe (deprecate, remove a tag,
    /// several publishes at once). Requests are held off while `change`
    /// runs, so they observe either none of it or all of it.
    pub fn update<R>(&self, change: impl FnOnce(&mut Universe) -> R) -> R {
        change(&mut lock(&self.shared.state).universe)
    }

    /// Apply `fault` to the next `count` requests on `route`. See
    /// [`Behaviors::inject`].
    pub fn inject(&self, route: Route, fault: Fault, count: usize) {
        lock(&self.shared.state)
            .behaviors
            .push_fault(route, fault, count);
    }

    /// Discard every injected fault that has not been consumed yet.
    pub fn clear_faults(&self) {
        lock(&self.shared.state).behaviors.faults.clear();
    }

    /// Every request received so far, on both origins, in arrival order.
    /// Requests that were refused (401, 404, 405, injected faults, ...) are
    /// included with the status they got; only bytes that never parsed as a
    /// request head are absent.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        lock(&self.shared.state).log.clone()
    }

    /// The logged requests `route` selects, in arrival order.
    pub fn requests_matching(&self, route: &Route) -> Vec<RecordedRequest> {
        lock(&self.shared.state)
            .log
            .iter()
            .filter(|request| route.matches(&request.kind))
            .cloned()
            .collect()
    }

    /// Forget the log, so a test can assert on one phase at a time.
    pub fn clear_requests(&self) {
        lock(&self.shared.state).log.clear();
    }

    /// How many times the packument of `name` was requested, whatever the
    /// answer was (a 304 and a 404 both count: each is a round trip the
    /// client chose to make).
    pub fn packument_fetches(&self, name: &str) -> usize {
        self.requests_matching(&Route::packument(name)).len()
    }

    /// How many times the tarball of `name@version` was requested on either
    /// origin, whatever the answer was. A redirected download therefore
    /// counts twice: once at the registry, once at the tarball host.
    pub fn tarball_fetches(&self, name: &str, version: &str) -> usize {
        self.requests_matching(&Route::tarball(name, version)).len()
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        // Each accept loop is parked in accept(); a throwaway connection
        // wakes it to see the flag. If a listener cannot be reached its
        // thread is left detached rather than joined forever.
        let addrs = [self.shared.registry_addr, self.shared.tarball_addr];
        for (acceptor, addr) in self.acceptors.drain(..).zip(addrs) {
            if TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok() {
                let _ = acceptor.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packument(name: &str) -> RequestKind {
        RequestKind::Packument {
            name: name.to_owned(),
        }
    }

    fn tarball(name: &str, version: &str) -> RequestKind {
        RequestKind::Tarball {
            name: name.to_owned(),
            version: version.to_owned(),
        }
    }

    #[test]
    fn classification() {
        assert_eq!(RequestKind::classify("/left-pad"), packument("left-pad"));
        for scoped in [
            "/@acme/cli",
            "/@acme%2fcli",
            "/@acme%2Fcli",
            "/%40acme%2fcli",
        ] {
            assert_eq!(
                RequestKind::classify(scoped),
                packument("@acme/cli"),
                "{scoped}"
            );
        }
        assert_eq!(
            RequestKind::classify("/left-pad/1.3.0"),
            RequestKind::Manifest {
                name: "left-pad".to_owned(),
                spec: "1.3.0".to_owned()
            }
        );
        assert_eq!(
            RequestKind::classify("/@acme%2fcli/latest"),
            RequestKind::Manifest {
                name: "@acme/cli".to_owned(),
                spec: "latest".to_owned()
            }
        );
        assert_eq!(
            RequestKind::classify("/left-pad/-/left-pad-1.3.0.tgz"),
            tarball("left-pad", "1.3.0")
        );
        assert_eq!(
            RequestKind::classify("/@acme/cli/-/cli-2.0.0-beta.1.tgz"),
            tarball("@acme/cli", "2.0.0-beta.1")
        );
        // A hyphenated name: the version is what follows the whole name.
        assert_eq!(
            RequestKind::classify("/a-b/-/a-b-1.0.0.tgz?x=1"),
            tarball("a-b", "1.0.0")
        );

        for other in [
            "/",
            "/@acme",
            "/left-pad/",
            "//left-pad",
            "/left-pad/-/other-1.0.0.tgz",
            "/left-pad/-/left-pad-.tgz",
            "/left-pad/-/left-pad-1.0.0.zip",
            "/left-pad/-/left-pad-1.0.0.tgz/extra",
            "/a/b/c",
            "/%zz",
            "*",
        ] {
            assert_eq!(RequestKind::classify(other), RequestKind::Other, "{other}");
        }
    }

    #[test]
    fn route_selection() {
        let manifest = RequestKind::Manifest {
            name: "@acme/cli".to_owned(),
            spec: "latest".to_owned(),
        };
        let cases: &[(Route, &[bool; 5])] = &[
            // packument(left-pad), tarball(left-pad@1.0.0),
            // packument(@acme/cli), manifest(@acme/cli), Other
            (Route::All, &[true, true, true, true, true]),
            (Route::Packuments, &[true, false, true, false, false]),
            (Route::Tarballs, &[false, true, false, false, false]),
            (
                Route::package("left-pad"),
                &[true, true, false, false, false],
            ),
            (
                Route::packument("left-pad"),
                &[true, false, false, false, false],
            ),
            (
                Route::tarball("left-pad", "1.0.0"),
                &[false, true, false, false, false],
            ),
            (
                Route::tarball("left-pad", "2.0.0"),
                &[false, false, false, false, false],
            ),
            (Route::scope("@acme"), &[false, false, true, true, false]),
            (Route::scope("acme"), &[false, false, true, true, false]),
            (Route::scope("@acm"), &[false, false, false, false, false]),
        ];
        let kinds = [
            packument("left-pad"),
            tarball("left-pad", "1.0.0"),
            packument("@acme/cli"),
            manifest,
            RequestKind::Other,
        ];
        for (route, expected) in cases {
            for (kind, expected) in kinds.iter().zip(expected.iter()) {
                assert_eq!(route.matches(kind), *expected, "{route:?} vs {kind:?}");
            }
        }
    }

    #[test]
    fn faults_are_consumed_in_injection_order_per_matching_route() {
        let mut behaviors = Behaviors::new()
            .inject(Route::packument("a"), Fault::ServerError, 2)
            .inject(Route::All, Fault::DropMidBody, 1)
            .inject(Route::packument("a"), Fault::Slow(Duration::ZERO), 0);
        assert_eq!(
            behaviors.take_fault(&packument("b")),
            Some(Fault::DropMidBody)
        );
        assert_eq!(behaviors.take_fault(&packument("b")), None);
        assert_eq!(
            behaviors.take_fault(&packument("a")),
            Some(Fault::ServerError)
        );
        assert_eq!(
            behaviors.take_fault(&packument("a")),
            Some(Fault::ServerError)
        );
        // The zero-count injection never fires.
        assert_eq!(behaviors.take_fault(&packument("a")), None);
    }

    #[test]
    fn bearer_tokens() {
        assert_eq!(bearer_token(Some("Bearer abc")), Some("abc"));
        assert_eq!(bearer_token(Some("bearer  abc ")), Some("abc"));
        assert_eq!(bearer_token(Some("Basic abc")), None);
        assert_eq!(bearer_token(Some("abc")), None);
        assert_eq!(bearer_token(None), None);
    }
}
