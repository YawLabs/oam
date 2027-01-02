//! oam's own HTTP connection pool for the fetch transport (#216).
//!
//! It replaces hyper-util's legacy `Client`, which -- on a cache-miss -- raced
//! a fresh connect against a pooled checkout and, when the pooled one won, drove
//! the started connect to completion and parked it idle having carried no
//! request. That spare held a `node:http` server's `close()` for the pool's 90 s
//! idle timeout, where undici (node's fetch) never opens a connection except to
//! send on it.
//!
//! This pool is **reuse-XOR-connect**: a request either takes an idle
//! connection or opens exactly one it will send on -- there is no spare. It also
//! gives `agent.destroy()` real teeth (divergence 38): [`Pool::destroy`] drops
//! every pooled sender, which ends its connection.
//!
//! Built on the low-level `hyper::client::conn::{http1,http2}` dispatchers over
//! [`OamConnector`] (reused verbatim), the same way `bridge.rs` and
//! `h2_session.rs` drive a single connection. The mechanics that matter:
//!
//! - **Liveness is the send handback, never `is_ready()`.** A FIN'd but
//!   not-yet-dropped connection still reports `is_ready() == true`
//!   (`http_client_stale_pool.rs`), so a checked-out connection is proven live
//!   only by `try_send_request`: if it hands the request back unsent
//!   (`TrySendError::take_message()`), the pool re-dials (hyper-util's
//!   `retry_canceled_requests`), gated on the connection having been reused. A
//!   request already on the wire (`is_incomplete_message`) is NOT retried here;
//!   it is surfaced for `send.rs`'s single idempotent stale-resend, so the two
//!   layers never double-send.
//! - **Parking is driven by the sender becoming ready again**, not by the
//!   response body: after an `Ok` send, the h1 sender is parked once its
//!   `poll_ready` re-arms (the dispatcher has drained the response). A dropped
//!   or half-read body errors that and closes the connection instead; a
//!   `content-length: 0` body re-arms at once and is pooled, keeping same-origin
//!   redirect reuse.
//! - **`ConnStats` is cloned at checkout** to snapshot the response-byte count,
//!   so `SendError::response_started` has its baseline and `send.rs`'s resend
//!   stays gated.
//! - **`ConnInfo` is re-attached** to every response (`res.extensions_mut()`),
//!   where hyper-util copied it, so `req.socket` facts survive.
//! - h2 multiplexes one connection per origin (its `SendRequest` is cloned per
//!   stream) and is evicted on a connection-level error so a retry re-dials.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::poll_fn;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http::uri::{Authority, Parts, Scheme};
use http::{Method, Request, Response, Uri};
use hyper::body::Incoming;
use hyper::client::conn::{http1, http2};
use hyper_util::rt::TokioExecutor;

use super::connector::{
    ConnCloser, ConnInfo, ConnStats, DialParams, HookPin, NeedsLookup, OamConnector, PeerProbe,
};
use super::redirect::{self, Rules};
use super::sent::Dispatched;
use super::tls_config::Alpn;
use super::transport::HeadAwaitsBody;
use super::{BoxError, ReqBody};

/// The pool is keyed on scheme + authority exactly as hyper-util was, so a
/// pooled connection is only ever reused for the origin it was opened to and
/// `host` and `host:443` stay distinct -- and, for https, on the ALPN offer
/// it was opened with: a request that offers `http/1.1` alone never rides
/// an h2 connection an `allowH2` request opened to the same origin, and
/// fetch and `https.request` keep to their own connections, as undici's pool
/// and an https.Agent do in node. (An http origin offers nothing; its key
/// carries [`Alpn::None`] whoever asks.)
type PoolKey = (Scheme, Authority, Alpn);
type H1Sender = http1::SendRequest<ReqBody>;
type H2Sender = http2::SendRequest<ReqBody>;

/// One reactor turn before a just-parked h1 connection is handed out (#155).
/// A server that answers and FINs in one callback (a 3xx then `end()`, a
/// keep-alive timeout) makes a connection parked moments ago the one whose
/// FIN can still be in flight: a request written at once races it, and
/// either lands in a close the server never reads (a double delivery after
/// oam's one resend) or fails a request oam may not send twice (RFC 9110
/// s9.2.2). The checkout sleeps until the entry is [`FRESH_GATE`] old, which
/// parks the send task on the reactor: the connection's own dispatcher polls
/// meanwhile -- hyper reads an idle connection before every write, and
/// `EagerTcp`'s peek asks the kernel -- so a FIN that lands during the wait
/// closes the entry, [`Pool::reuse_h1`] skips it, and the request dials
/// fresh instead of racing. Node takes a turn of its own here (its event
/// loop reads the FIN before it writes); this is oam's. A timing heuristic,
/// swept against node (issue #155's tables) from 0 to 5 ms on Windows
/// arm64: 0 reproduces the gap (across the gate-off runs: GET+302 doubles
/// 7-59, POST-after-200+FIN failures 6-31, GET doubles 0-26 per 1,000),
/// 1 ms onward measured at node's 0/0 across all three open rows, so 1 ms
/// is the smallest clean window. The window is waited out by yielding, not
/// on a timer (see [`yield_until`]): a timer's park rounds a 1 ms wait up to
/// the OS timer tick, about 10-16 ms on Windows (#506). No env knob: the
/// sweep is done, and a gate a deployment can silently disable is a gate
/// that rots.
///
/// Raising the Windows timer resolution instead (`timeBeginPeriod`, or a
/// scoped high-resolution waitable timer) was considered and declined
/// (#507); the measurements are in `docs/design/windows-timer-resolution.md`:
/// no other per-operation timer wait is left on a hot path, node pays the
/// same tick so raising oam's would diverge from it, and a high-resolution
/// timer still cannot deliver a sub-millisecond wait (measured p50 1.3-1.4 ms
/// for a 1 ms request), so it could not shrink this window either.
///
/// h1 only: an [`H2Entry`] carries no park time (no `parked_at`), so an h2
/// reuse is unchanged -- gating one would add a field, not a flag. The cost
/// falls only on a connection parked within the window. With the yielding
/// wait, back-to-back fetches on one pooled connection measured 1.3-1.4 ms
/// per request against 1.0-1.3 ms spaced past the window (Windows arm64,
/// 2026-11-29); with the timer wait it was 10.1 ms (#506).
///
/// Measured the same day: the window can no longer be shown to matter on
/// loopback. With FRESH_GATE set to 0, #155's three e2e tests still passed
/// (3 runs), and a sweep of 400 fresh origins (so #312's learning never
/// applies) that answers `200` and closes, then POSTs onto the just-parked
/// connection, lost no POST and read none twice -- the same as node, 0.22.0
/// and this wait. The gate stays: it is what #155's tables were measured
/// with, and a slower link or a busier host widens the race it covers.
///
/// RE-SWEPT 2026-12-18 (Windows arm64, oam 0.25.0 + this change): 250 us is
/// the new window. Evidence: #155's three e2e tests (`a_post_written_after_
/// a_just_pooled_connections_fin_is_not_lost`, `a_get_hop_after_a_302_and_
/// fin_is_read_exactly_once`, `the_fin_gate_holds_over_tls_for_a_get_hop_and_
/// a_post_after_a_fin`) in the debug test binary passed 5 runs out of 5 (0
/// failures, 15 test executions); `a_just_parked_entry_delays_the_checkout_
/// by_the_fresh_gate` passed 10 runs out of 10 at this window (one failure
/// before that sweep happened while other builds were saturating the box --
/// it is a timing test and was alone in failing); the benchmark's http
/// fixture (node:http loopback server, 200 sequential fetch) went from
/// 1.21 ms/req back-to-back at 1 ms to 0.50-0.52 ms/req at 250 us (node
/// 0.28-0.42, bun 0.09-0.11), and with a 2 ms pause between requests oam
/// (2.347 ms/req) tracks node (2.189) -- the gate is now a small part of
/// the per-request cost, not the whole of it. NOT re-swept: TLS, WAN, and
/// the 400-fresh-origins loop; a slower link or a busier host widens the
/// race this window covers. 0 us was tried in the aborted run before this
/// one with no recorded sweep, so it is not claimed here.
///
/// A PROVEN origin (see [`FRESH_PROOFS`]) skips the wait for a request that
/// may be resent: two parked connections in a row found still open
/// [`SETTLE`] after parking is what proves it, never a response head (an
/// origin that answers and closes still answers a reuse that beats its FIN),
/// and a `POST` pays the gate whatever its origin has proven.
///
/// 2026-12-31: a plain-TCP connection's socket is peeked before the gate
/// (see `ConnStats::peer_probe` and `EagerTcp::peek_handle`). A peek that
/// finds a FIN or reset already queued drops the entry at once and marks the
/// origin, without waiting the window out -- on EVERY checkout, proven origin
/// or not and whatever the method. It does NOT skip the gate for anything
/// else: a non-destructive `MSG_PEEK` only reports a close that has already
/// reached the kernel, so a server that answers and FINs in one callback
/// reads `Alive` while its FIN is still in flight -- the very race this gate
/// covers (a resend repairs a GET, but an idempotent PUT or DELETE with a
/// streaming body that cannot be replayed is lost like a POST). So every
/// unproven origin still pays the gate, whatever the peek says; unread bytes
/// (`Pending`), a failed probe (`Unknown`), every POST and every TLS
/// connection (no probe handle: the socket holds ciphertext) take it too;
/// and only a proven origin's resendable request skips the WAIT
/// ([`FRESH_PROOFS`]).
const FRESH_GATE: Duration = Duration::from_micros(250);

/// How many parked h1 connections an unmarked origin must have kept open
/// past [`SETTLE`] before it stops paying [`FRESH_GATE`] on its just-parked
/// entries. The evidence is the idle survival, never a response head: a
/// connection an origin answers on and then closes still answers a reuse that
/// beats its FIN, so counting heads would prove an origin that closes right
/// after answering -- the very behaviour the gate covers -- and skip the gate
/// for the next just-parked entry (#155 again). A connection found still open
/// at a checkout at least [`SETTLE`] after it was parked is one the origin
/// did not close after its last answer. Two in a row rather than one, because
/// an origin can mix the two behaviours on one host:port (a `/redir` that
/// answers and closes, a `/final` that keeps alive), and one surviving
/// connection is not evidence about the next. A failure resets the count and
/// marks the origin ([`PoolInner::saw_an_early_close`]), which clears it
/// outright; a mark that runs out ([`DISTRUST`]) leaves the origin unproven,
/// gated until it proves itself again.
///
/// And the proof never skips the gate for a request that may not be sent
/// twice (a method [`super::send::is_idempotent`] refuses, `POST` above all):
/// a hop written into a close is repaired by a resend, a lost `POST` is not.
/// So a proven origin's `GET`s skip [`FRESH_GATE`]; its `POST`s still pay it.
const FRESH_PROOFS: u8 = 2;

/// How long a connection has to sit idle before it has shown it is staying
/// open, for an origin that has closed one right after answering on it
/// (#312). Also what "right after" means: a parked connection that a
/// checkout finds dead within this long of its being parked is what marks
/// its origin -- the pool sees a close only when it next goes to use the
/// connection, so requests further apart than this never mark one, and
/// never needed to.
///
/// Why there is such a rule. A server that answers and closes in one go --
/// a 3xx then `end()`, an answer on the last request of a keep-alive budget
/// -- leaves a pooled connection whose close is still on its way, and
/// [`FRESH_GATE`] only covers a close that takes about `FRESH_GATE` long (the
/// 2026-12-18 re-sweep shrank it from a millisecond to 250 us). Over
/// TLS it takes longer: the close is a close_notify record the server sends
/// a turn or more of its event loop after the answer, and those turns are
/// long while it is busy with other handshakes. Measured against a node
/// v22.22.2 TLS server in its own process (1,000 `GET` + `302` hops and 400
/// `POST`s, the plain-TCP sibling and node's own client as controls):
///
/// | client, window            | hops read twice | POSTs through |
/// |---------------------------|-----------------|---------------|
/// | node                      | 0               | 400           |
/// | oam, plain TCP, 1 ms      | 0               | 400           |
/// | oam, TLS, 1 ms            | 102-135         | 288-313       |
/// | oam, TLS, 3 ms            | 12-40           | 371-372       |
/// | oam, TLS, 10 ms           | 1-2             | 384-393       |
/// | oam, TLS, 30 ms           | 0               | 400           |
/// | oam, TLS, this rule       | 0-1             | 400           |
///
/// A window long enough to cover it (30 ms) tripled the run. So the pool
/// does not wait longer; it learns. An origin seen to close a connection
/// right after parking it is not handed a just-parked connection again for
/// [`DISTRUST`]: such a request dials, which is what it would have had to do
/// anyway once the write met the close, without the request being read
/// twice or lost on the way. A connection that has sat idle this long has
/// outlived any close that was coming with its last answer, and is reused
/// as before; and an origin never seen to do it is not affected at all.
///
/// The cost is to a marked origin's requests that follow one another
/// closely: each dials. Of the connections those leave, one is parked to
/// settle and the rest are closed (`on_success`), so the origin does not
/// end up with a connection per request. An origin marked on one stray
/// close -- a restart, an idle timeout that fell just after an answer --
/// pays that for [`DISTRUST`] too; a request whose own body failed does not
/// mark one, nor does a connection JS closed itself. What is not covered is the first request or two to an origin
/// that does close this way, before there is anything to have learned from.
const SETTLE: Duration = Duration::from_millis(250);

/// How long an origin stays marked after it last closed a connection right
/// after answering on it.
const DISTRUST: Duration = Duration::from_secs(60);

/// How long a checkout must wait before taking the entry parked at
/// `parked_at`: `None` when it is already [`FRESH_GATE`] old, else the
/// remaining time. Pure -- the reactor belongs to [`Pool::reuse_h1`].
fn fresh_delay(parked_at: Instant, now: Instant, window: Duration) -> Option<Duration> {
    let age = now.saturating_duration_since(parked_at);
    // `then`, not `then_some`: the subtraction must not evaluate when the
    // entry is already window-old (Duration subtraction panics on overflow).
    (age < window).then(|| window - age)
}

/// Wait until `deadline` -- or until `done` says the wait is over -- by
/// yielding to the scheduler, never by arming a timer, so the wait lasts
/// what the window says and not the OS timer tick a timer's park rounds up
/// to.
///
/// Each yield drives the I/O driver, which is what lets a connection's own
/// dispatcher read a FIN that lands meanwhile: `yield_now` defers the task
/// (tokio's `context::defer`), and a worker with nothing else to run polls
/// the driver with a zero timeout (`park_yield`) before it wakes deferred
/// tasks; one with other work polls the driver every `event_interval`
/// ticks. The cost is a worker kept busy for the rest of the window -- at
/// most [`FRESH_GATE`], and only for a connection parked within it.
async fn yield_until(deadline: Instant, mut done: impl FnMut() -> bool) {
    loop {
        tokio::task::yield_now().await;
        if done() || Instant::now() >= deadline {
            return;
        }
    }
}

/// hyper-util's `pool_idle_timeout`, the reqwest default oam inherited.
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
/// The reaper never wakes sooner than this after its last pass (hyper-util's
/// `MIN_CHECK`): connections parked within it of each other close together.
const MIN_REAP_TICK: Duration = Duration::from_millis(90);
/// At most one retry after a reused connection hands a request back unsent; a
/// fresh connection is never retried, so the loop settles in two.
const MAX_ATTEMPTS: usize = 2;

/// How one request may get a connection it has to open: the request's own
/// connect parameters, which every request sharing a pool carries for
/// itself.
pub(crate) struct Dial {
    /// undici's connect timeout (`OamConnector::connect_within`); `None` is
    /// none.
    pub(crate) connect_timeout: Option<Duration>,
    /// What a connection this request opens to an https origin offers, and
    /// which pooled connections it may take.
    pub(crate) alpn: Alpn,
    /// node's happy-eyeballs attempt timeout, for this request's dials.
    pub(crate) attempt_timeout: Duration,
    /// On a lookup-hooked pool, the hook's answer the request was resumed
    /// with: it OPENS a connection (the hook was asked for one, and undici
    /// asks it once per connection), so the request takes no idle one, and
    /// it is spent on that one dial.
    pub(crate) pin: Option<HookPin>,
    /// dns's result order, for this request's dials ([`DialParams`]). A
    /// pooled connection is reused whatever order opened it, as undici's
    /// origin-keyed pool reuses it (measured on node v22.22.2).
    pub(crate) dns_order: crate::dns::ResultOrder,
    /// The TLS version range of the https handshakes this request's dials
    /// make ([`DialParams::tls_range`]). A pooled connection is reused
    /// whatever range it was opened under, as node's undici reuses its own.
    pub(crate) tls_range: super::tls_config::TlsRange,
}

/// A runtime's owned connection pool. Cloning shares the connections.
#[derive(Clone)]
pub(crate) struct Pool {
    connector: OamConnector,
    inner: Arc<PoolInner>,
}

struct PoolInner {
    /// Parked HTTP/1 senders, newest at the back.
    idle: Mutex<HashMap<PoolKey, VecDeque<IdleH1>>>,
    /// One multiplexed HTTP/2 sender per origin.
    h2: Mutex<HashMap<PoolKey, H2Entry>>,
    /// `Some(90s)` for a pooling client; `None` for the supplied route, which
    /// never parks and never reuses (each supplied connection is used once):
    /// `on_success` and `connect` keep nothing of it in `idle` or `h2`.
    idle_timeout: Option<Duration>,
    /// Bumped by [`Pool::destroy`]; a connection from an older generation is
    /// never re-parked.
    generation: AtomicU64,
    /// The idle reaper is spawned once, on the first park.
    reaper_started: AtomicBool,
    /// Origins that closed a connection right after answering on it, and
    /// until when each is remembered for it: see [`SETTLE`].
    closes_early: Mutex<HashMap<PoolKey, Instant>>,
    /// Consecutive parked connections found still open past [`SETTLE`], per
    /// origin (capped at [`FRESH_PROOFS`]): an origin at the cap is proven to
    /// keep parked connections alive and skips [`FRESH_GATE`] for requests
    /// that may be resent (see [`Pool::reuse_h1`]). Cleared by an early close
    /// ([`PoolInner::saw_an_early_close`]), so a marked origin is never
    /// proven.
    fresh_proven: Mutex<HashMap<PoolKey, u8>>,
}

struct IdleH1 {
    sender: H1Sender,
    /// The pool's own stats copy (shared counters, no checkout baseline).
    stats: ConnStats,
    info: ConnInfo,
    proxied: bool,
    parked_at: Instant,
}

impl IdleH1 {
    /// The connection is closed, or its peer has said it is closing: the
    /// dispatcher has processed a FIN, or the TLS session has read the
    /// peer's close_notify (which can arrive with the answer itself, where
    /// no later read is there to notice it).
    fn is_dead(&self) -> bool {
        self.sender.is_closed() || self.stats.peer_closed()
    }

    /// Alive, and parked less than [`SETTLE`] ago: what a marked origin is
    /// not handed. A dead one is not settling; it is to be dropped.
    fn settling(&self, now: Instant) -> bool {
        !self.is_dead() && now.saturating_duration_since(self.parked_at) < SETTLE
    }
}

struct H2Entry {
    sender: H2Sender,
    stats: ConnStats,
    info: ConnInfo,
    proxied: bool,
}

impl Pool {
    /// A pooling client (`Some(idle_timeout)`), or a non-pooling one (`None`)
    /// for the supplied route.
    pub(crate) fn new(connector: OamConnector, idle_timeout: Option<Duration>) -> Pool {
        Pool {
            connector,
            inner: Arc::new(PoolInner {
                idle: Mutex::new(HashMap::new()),
                h2: Mutex::new(HashMap::new()),
                idle_timeout,
                generation: AtomicU64::new(0),
                reaper_started: AtomicBool::new(false),
                closes_early: Mutex::new(HashMap::new()),
                fresh_proven: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// A pooling client with hyper-util's 90 s idle timeout.
    pub(crate) fn pooled(connector: OamConnector) -> Pool {
        Pool::new(connector, Some(DEFAULT_IDLE_TIMEOUT))
    }

    /// Drop every pooled connection: `agent.destroy()`. Any in-flight request
    /// keeps its own sender and finishes, but on an older generation, so its
    /// connection is not re-parked.
    ///
    /// The generation is bumped BEFORE the idle list is cleared, and a park
    /// compares it under the idle lock ([`PoolInner::park`]): a park that
    /// takes the lock first is cleared here, one that takes it after sees
    /// the new generation and drops its connection. An h2 connection whose
    /// dial straddles the destroy is held to the same rule under the h2 lock
    /// ([`PoolInner::keep_h2`]).
    pub(crate) fn destroy(&self) {
        self.inner.generation.fetch_add(1, Ordering::Relaxed);
        self.inner
            .idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.inner
            .h2
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        // An emptied pool has learned nothing about its origins either: the
        // marks and proofs describe connections that no longer exist, and a
        // long-lived runtime would otherwise keep one entry per origin ever
        // contacted.
        self.inner
            .closes_early
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.inner
            .fresh_proven
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Send one request on this pool. `close_requested` is set when the request
    /// carried `Connection: close` (h1), so its connection is not re-parked.
    /// `dial` is how a connection this request has to open is made; it is
    /// the request's own, so a fetch and an `http.request` sharing the pool
    /// each connect under theirs. `follows` names the rules a 3xx answer to
    /// it is followed by, if it is: a redirect whose next hop keeps a method
    /// that is not idempotent never sends that hop on this connection
    /// ([`retires_for_the_hop`]).
    ///
    /// On a lookup-hooked pool, a request that has to open a connection to
    /// a host name without a hook answer for it fails with [`NeedsLookup`]
    /// and the request handed back unsent ([`PoolFail::returned`]), for the
    /// caller to send again with the answer.
    pub(crate) async fn request(
        &self,
        mut req: Request<ReqBody>,
        close_requested: bool,
        mut dial: Dial,
        follows: Option<Rules>,
    ) -> Result<Response<Incoming>, Box<PoolFail>> {
        let Some(key) = pool_key(req.uri(), dial.alpn) else {
            return Err(Box::new(PoolFail {
                error: PoolError::connect(Box::<dyn std::error::Error + Send + Sync>::from(
                    "request url has no scheme or authority",
                )),
                reused: false,
                response_started: false,
                conn: None,
                returned: None,
            }));
        };
        let is_connect = req.method() == Method::CONNECT;
        // A method that may go out again (RFC 9110 s9.2.2): only those may
        // skip the fresh gate on a proven origin (see [`FRESH_PROOFS`]).
        let may_resend = super::send::is_idempotent(req.method());
        // Only a request that could not be sent again needs its method after
        // the send (a standard method's clone allocates nothing).
        let unresendable = follows
            .filter(|_| !super::send::is_idempotent(req.method()))
            .map(|rules| (rules, req.method().clone()));
        // hyper-util saves the request's absolute URI and restores it before
        // each attempt's origin/absolute rewrite, so a retry does not rewrite an
        // already-rewritten URI.
        let original_uri = req.uri().clone();
        // A hook answer opens a connection of its own: see `Dial::pin`.
        let mut allow_reuse = dial.pin.is_none();

        for _ in 0..MAX_ATTEMPTS {
            // The pool's generation as this attempt takes its connection: a
            // `destroy` from here on -- while the request waits for its
            // head as much as while its body drains -- keeps the connection
            // out of the pool it emptied (`on_success`, `PoolInner::park`).
            let generation = self.inner.generation.load(Ordering::Relaxed);
            let conn = match self
                .checkout(&key, allow_reuse, may_resend, &mut dial, generation)
                .await
            {
                Ok(conn) => conn,
                Err(Checkout::NeedsLookup(needed)) => {
                    // Unsent, and as the caller built it: a retry below
                    // handed it back with its URI already rewritten.
                    *req.uri_mut() = original_uri;
                    return Err(Box::new(PoolFail {
                        error: PoolError::connect(Box::new(needed)),
                        reused: false,
                        response_started: false,
                        conn: None,
                        returned: Some(req),
                    }));
                }
                Err(Checkout::Failed(error)) => {
                    return Err(Box::new(PoolFail {
                        error: PoolError::connect(error),
                        reused: false,
                        response_started: false,
                        conn: None,
                        returned: None,
                    }));
                }
            };
            // `attempt_stats` carries this attempt's `read` baseline, snapshotted
            // at checkout before any byte of its response could arrive.
            let Conn {
                proto,
                stats: attempt_stats,
                mut info,
                proxied,
                is_h2,
                key: conn_key,
                parked_for,
            } = conn;
            // A connection that fails the request it was just reused for,
            // through no doing of the request's own, was closing when it was
            // taken.
            let closed_early = parked_for.is_some_and(|parked| parked < SETTLE);
            let closed_early = move |stats: &ConnStats| closed_early && !stats.closed_here();
            // The request has a connection, and hyper writes it as soon as
            // it is handed over: node's 'finish' for http.request, and where
            // undici's headersTimeout starts (`sent`).
            if let Some(dispatched) = req.extensions().get::<Dispatched>() {
                dispatched.fire_on(info.connection);
            }
            info.take_lease();
            // A streamed body whose head waits for it: the connection is
            // there, and nothing goes out before the first chunk. A body
            // that fails first fails the request unsent; the connection,
            // which carried nothing, goes with it.
            if let Some(gate) = req.extensions_mut().remove::<HeadAwaitsBody>()
                && let Err(error) = gate.prime(&mut req).await
            {
                drop(proto);
                return Err(Box::new(PoolFail {
                    error: PoolError::body(error),
                    reused: false,
                    response_started: false,
                    conn: Some(info),
                    returned: None,
                }));
            }
            *req.uri_mut() = original_uri.clone();
            set_host_header(&mut req, is_h2);
            rewrite_request_uri(req.uri_mut(), is_h2, proxied, is_connect);

            match send_on(proto, req).await {
                SendResult::Ok(mut response, proto) => {
                    // Count this use so the connection's next checkout reports it
                    // as reused (the result is only needed on a failure).
                    attempt_stats.count_one();
                    response.extensions_mut().insert(info.clone());
                    let retire = unresendable.as_ref().is_some_and(|(rules, method)| {
                        retires_for_the_hop(&response, method, *rules)
                    });
                    self.on_success(
                        proto,
                        conn_key,
                        info,
                        proxied,
                        &mut response,
                        close_requested || retire,
                        generation,
                    );
                    return Ok(response);
                }
                SendResult::Unsent(returned, error, proto) => {
                    let reused = attempt_stats.count_one();
                    let response_started = attempt_stats.response_started();
                    if closed_early(&attempt_stats) {
                        self.inner.saw_an_early_close(&conn_key);
                    }
                    self.on_failure(proto, is_h2, &conn_key);
                    if reused && allow_reuse {
                        // A pooled connection handed the request back unsent:
                        // re-dial and send it on a fresh one (retry_canceled).
                        // No connection has it while that one dials, so a
                        // headers timeout stops until its checkout (`sent`).
                        if let Some(dispatched) = returned.extensions().get::<Dispatched>() {
                            dispatched.unsent();
                        }
                        req = returned;
                        allow_reuse = false;
                        continue;
                    }
                    return Err(Box::new(PoolFail {
                        error: PoolError::send(error),
                        reused,
                        response_started,
                        conn: Some(info),
                        returned: None,
                    }));
                }
                SendResult::Sent(error, proto) => {
                    let reused = attempt_stats.count_one();
                    let response_started = attempt_stats.response_started();
                    // Only when nothing of an answer came back -- a
                    // connection that failed part way through one was not
                    // closing -- and not when it is the request's own body
                    // that failed, which says nothing about the origin.
                    if closed_early(&attempt_stats) && !response_started && !error.is_user() {
                        self.inner.saw_an_early_close(&conn_key);
                    }
                    self.on_failure(proto, is_h2, &conn_key);
                    return Err(Box::new(PoolFail {
                        error: PoolError::send(error),
                        reused,
                        response_started,
                        conn: Some(info),
                        returned: None,
                    }));
                }
            }
        }

        // Unreachable: the one retry dials a fresh connection, which is never
        // retried, so the second ([`MAX_ATTEMPTS`]) attempt always returns.
        // Surface an error rather than panic.
        Err(Box::new(PoolFail {
            error: PoolError::connect(Box::<dyn std::error::Error + Send + Sync>::from(
                "connection retries exhausted",
            )),
            reused: false,
            response_started: false,
            conn: None,
            returned: None,
        }))
    }

    /// Reuse an idle connection for `key`, or open exactly one. Never both.
    /// A hooked pool opens one to a host name only with the hook's answer
    /// for it, which the dial spends. `generation` is the pool's as the
    /// attempt began: an h2 connection opened here joins the pool only if no
    /// destroy has landed since ([`PoolInner::keep_h2`]).
    async fn checkout(
        &self,
        key: &PoolKey,
        allow_reuse: bool,
        may_resend: bool,
        dial: &mut Dial,
        generation: u64,
    ) -> Result<Conn, Checkout> {
        if allow_reuse && self.inner.idle_timeout.is_some() {
            if let Some(conn) = self.reuse_h2(key) {
                return Ok(conn);
            }
            if let Some(conn) = self.reuse_h1(key, may_resend).await {
                return Ok(conn);
            }
        }
        let uri = domain_as_uri(key);
        let pin = match self.connector.needs_lookup(&uri) {
            None => None,
            Some(needed) => match dial.pin.take() {
                Some(pin) if pin.key == needed.key => Some(pin),
                _ => return Err(Checkout::NeedsLookup(needed)),
            },
        };
        let params = DialParams {
            attempt_timeout: dial.attempt_timeout,
            pin,
            dns_order: dial.dns_order,
            tls_range: dial.tls_range,
        };
        self.connect(key, uri, dial.connect_timeout, params, generation)
            .await
            .map_err(Checkout::Failed)
    }

    /// An h2 entry is handed out as it stands: `H2Entry` carries no park
    /// time, so [`FRESH_GATE`] -- which the pool applies only to a just-
    /// parked h1 entry -- cannot delay an h2 checkout. Gating one would add
    /// a field, not a flag (see the gate's doc). Hold the line if that
    /// field ever arrives.
    fn reuse_h2(&self, key: &PoolKey) -> Option<Conn> {
        let mut map = self.inner.h2.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.get(key)?;
        // A dead h2 connection is dropped, not handed out; the send handback is
        // still the authoritative guard for one whose GOAWAY is in flight.
        if entry.sender.is_closed() {
            map.remove(key);
            return None;
        }
        Some(Conn {
            proto: Proto::H2(entry.sender.clone()),
            stats: entry.stats.clone(),
            info: entry.info.clone(),
            proxied: entry.proxied,
            is_h2: true,
            key: key.clone(),
            parked_for: None,
        })
    }

    /// Whether a request for `uri` offering `alpn` would find a connection
    /// to reuse right now: a live h2 connection to the origin, or a live,
    /// unexpired idle h1 one that a checkout would hand out (for an origin
    /// marked as closing early, one parked at least [`SETTLE`] ago). A look, not a reservation -- another request
    /// can take it first, and the checkout then decides afresh.
    pub(crate) fn has_idle(&self, uri: &Uri, alpn: Alpn) -> bool {
        let Some(key) = pool_key(uri, alpn) else {
            return false;
        };
        if self.inner.idle_timeout.is_none() {
            return false;
        }
        let h2_live = self
            .inner
            .h2
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .is_some_and(|entry| !entry.sender.is_closed());
        if h2_live {
            return true;
        }
        let now = Instant::now();
        // The entries in the order a checkout meets them, and with what it
        // would learn on the way: a dead one it drops can mark the origin.
        let mut marked = self.inner.closes_early(&key, now);
        let map = self.inner.idle.lock().unwrap_or_else(|e| e.into_inner());
        for entry in map.get(&key).into_iter().flatten() {
            if self
                .inner
                .idle_timeout
                .is_some_and(|timeout| idle_left(timeout, now, entry.parked_at).is_none())
            {
                continue;
            }
            if entry.is_dead() {
                marked |= now.saturating_duration_since(entry.parked_at) < SETTLE
                    && !entry.stats.closed_here();
                continue;
            }
            return !(marked && entry.settling(now));
        }
        false
    }

    /// Take the front idle h1 connection for `key`, or nothing: expired and
    /// dead entries (a closed sender, or a TLS session that has read its
    /// peer's close_notify) are dropped, their sender closing the
    /// connection, and one found dead within [`SETTLE`] of being parked
    /// marks its origin; a live one is handed out -- unless its origin is
    /// marked and it was parked less than [`SETTLE`] ago, when it is left
    /// where it is and the request dials (#312).
    ///
    /// #155: the entry is POPPED FIRST, so the one aged by the wait below is
    /// the one used -- a concurrent checkout cannot steal it mid-wait and
    /// leave this request racing a younger entry it never aged. The wait
    /// parks the send task until the entry is [`FRESH_GATE`] old: the
    /// connection's own dispatcher polls meanwhile (hyper reads the idle
    /// connection before every write, `EagerTcp`'s peek asks the kernel), so
    /// a server's FIN that was in flight lands, its EOF read closes the
    /// sender, and the re-check here drops it -- the request dials fresh
    /// instead of writing into the close. An entry already window-old (the
    /// steady-state reuse) waits nothing.
    ///
    /// The wait is [`yield_until`], not a timer: a 1 ms `tokio::time::sleep`
    /// lasts a whole OS timer tick wherever the scheduler's park rounds its
    /// timeout up to one -- about 10-16 ms on Windows unless something raises
    /// the timer resolution -- so every back-to-back reuse paid that, not the
    /// window (fetch and `http.get` on loopback: 10.08 ms per request against
    /// 1.06 ms with the requests spaced past the window, node 0.41 ms).
    async fn reuse_h1(&self, key: &PoolKey, may_resend: bool) -> Option<Conn> {
        loop {
            let now = Instant::now();
            // Read before the idle lock: the two are never held together.
            let marked = self.inner.closes_early(key, now);
            // Pop under the lock; nothing else can take this entry after.
            let entry = {
                let mut map = self.inner.idle.lock().unwrap_or_else(|e| e.into_inner());
                let deque = map.get_mut(key)?;
                // An origin that closes right after answering: only a
                // connection that has outlived that is handed out. The
                // front one -- the oldest, entries being parked at the back
                // -- has not, so it is never taken off: the request dials.
                if marked && deque.front().is_some_and(|front| front.settling(now)) {
                    return None;
                }
                let entry = deque.pop_front();
                if deque.is_empty() {
                    map.remove(key);
                }
                entry
            }?;
            if let Some(timeout) = self.inner.idle_timeout
                && idle_left(timeout, now, entry.parked_at).is_none()
            {
                continue; // expired -> drop, close
            }
            let parked_for = now.saturating_duration_since(entry.parked_at);
            if entry.is_dead() {
                // Drop (lazy skip). One found dead this soon after it was
                // parked marks the origin, unless the close was ours.
                if parked_for < SETTLE && !entry.stats.closed_here() {
                    self.inner.saw_an_early_close(key);
                }
                continue;
            }
            // Still open this long after it was parked: the origin keeps
            // parked connections alive (see [`FRESH_PROOFS`]). Evidence taken
            // here, at the survival, never from a response head.
            if parked_for >= SETTLE {
                self.inner.note_reuse_success(key);
            }
            // A plain-TCP connection's socket gets a direct answer: one
            // non-destructive MSG_PEEK says whether a FIN or reset is
            // already queued (`ConnStats::peer_probe`). `Closed` drops the
            // entry at once -- the dispatcher had not processed the close
            // yet -- and marks the origin like any other early close. That
            // check runs for EVERY popped entry: proven origin or not, any
            // method (a proven origin's resendable request skips only the
            // WAIT below, never this probe). That is the probe's whole job:
            // `MSG_PEEK` cannot see a FIN still in flight, so `Alive` is NOT
            // proof no close is coming, and an unproven origin's request --
            // an idempotent GET included, which can be read twice or, with a
            // non-replayable streaming body, lost for good -- still pays the
            // gate below. `Alive`, `Pending` and `Unknown` alike fall through
            // to the wait; a proven origin's resendable request skips only
            // the wait (see [`FRESH_PROOFS`]), and a POST pays the gate
            // whatever the socket says. TLS has no probe handle and keeps
            // the time gate unchanged.
            if entry.stats.peer_probe() == PeerProbe::Closed {
                if !entry.stats.closed_here() {
                    self.inner.saw_an_early_close(key);
                }
                continue;
            }
            if let Some(delay) = fresh_delay(entry.parked_at, now, FRESH_GATE)
                && !(may_resend && self.inner.fresh_proven(key))
            {
                yield_until(now + delay, || entry.is_dead()).await;
                if entry.is_dead() {
                    // The close landed during the wait -> drop.
                    if !entry.stats.closed_here() {
                        self.inner.saw_an_early_close(key);
                    }
                    continue;
                }
            }
            let stats = entry.stats.clone();
            return Some(Conn {
                proto: Proto::H1(entry.sender, entry.stats),
                stats,
                info: entry.info,
                proxied: entry.proxied,
                is_h2: false,
                key: key.clone(),
                parked_for: Some(parked_for),
            });
        }
    }

    async fn connect(
        &self,
        key: &PoolKey,
        uri: Uri,
        connect_timeout: Option<Duration>,
        params: DialParams,
        generation: u64,
    ) -> Result<Conn, BoxError> {
        let conn = self
            .connector
            .clone()
            .connect_within(uri, key.2, connect_timeout, params)
            .await?;
        let is_h2 = conn.negotiated_h2();
        let proxied = conn.is_proxied();
        let pool_stats = conn.pool_stats();
        let info = conn.conn_info();
        let stats = pool_stats.clone();
        if is_h2 {
            let (sender, connection) = http2::handshake(TokioExecutor::new(), conn)
                .await
                .map_err(|e| Box::new(e) as BoxError)?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            // A pool that does not pool (the supplied route's) keeps no
            // entry: nothing would reuse it or reap it, and it would hold
            // the connection open until the pool itself went. The request's
            // own sender carries its stream. Nor does a pool destroyed while
            // the connection was dialled: it is the request's alone.
            if self.inner.idle_timeout.is_some() {
                let entry = H2Entry {
                    sender: sender.clone(),
                    stats: pool_stats,
                    info: info.clone(),
                    proxied,
                };
                if self.inner.keep_h2(key.clone(), entry, generation) {
                    // The reaper drops the entry once its connection closes,
                    // in a pool that never parks an h1 one as much.
                    self.inner.ensure_reaper();
                }
            }
            Ok(Conn {
                proto: Proto::H2(sender),
                stats,
                info,
                proxied,
                is_h2: true,
                key: key.clone(),
                parked_for: None,
            })
        } else {
            let (sender, connection) = http1::handshake(conn)
                .await
                .map_err(|e| Box::new(e) as BoxError)?;
            // JS may close the connection through a response it carried
            // (`req.socket.destroy()` / `resetAndDestroy()`): the task then
            // drops it, mid-response or idle in the pool alike.
            let closer = info.connection.and_then(ConnCloser::find);
            let closed_here = stats.closed_here_flag();
            tokio::spawn(async move {
                match closer {
                    Some(closer) => {
                        // The close first: a body JS drops right after asking
                        // (the destroyed socket's response) must not get
                        // hyper to shut the connection down with a FIN ahead
                        // of the reset.
                        tokio::select! {
                            biased;
                            // Said before the connection drops, so the pool
                            // never takes this close for the origin's.
                            () = closer.requested() => closed_here.store(true, Ordering::Release),
                            _ = connection.with_upgrades() => {}
                        }
                    }
                    None => {
                        let _ = connection.with_upgrades().await;
                    }
                }
            });
            Ok(Conn {
                proto: Proto::H1(sender, pool_stats),
                stats,
                info,
                proxied,
                is_h2: false,
                key: key.clone(),
                parked_for: None,
            })
        }
    }

    /// After an `Ok` send: park an h1 connection once its sender re-arms (the
    /// response drained) unless the request or response asked to close it; an
    /// h2 connection stays in its entry for the next stream. An h1 response
    /// carries a [`Released`] that settles once the connection is parked or
    /// closed. A pool that does not pool (no idle timeout: the supplied
    /// route's) parks nothing: its connection closes once the response has
    /// drained, and an h2 one when its last stream is done.
    ///
    /// `gen_id` is the pool's generation from before the connection was
    /// checked out for this request (`request`): a `destroy` at any point
    /// since -- the wait for the head included -- keeps it from being parked.
    #[allow(clippy::too_many_arguments)]
    fn on_success(
        &self,
        sender: Proto,
        key: PoolKey,
        info: ConnInfo,
        proxied: bool,
        response: &mut Response<Incoming>,
        close_requested: bool,
        gen_id: u64,
    ) {
        let Proto::H1(mut sender, stats) = sender else {
            // h2: `connect` put the entry in the map (of a pooling pool, and
            // only if no destroy came first: `PoolInner::keep_h2`).
            return;
        };
        let should_park = !close_requested
            && !says_close(response.headers())
            && self.inner.idle_timeout.is_some();
        let inner = Arc::downgrade(&self.inner);
        let (released, settles) = tokio::sync::watch::channel(());
        response.extensions_mut().insert(Released(settles));
        tokio::spawn(async move {
            // Dropped on every way out of this task -- after the park, or
            // with the connection -- which is what `Released` waits for.
            let _released = released;
            // Wait until the dispatcher wants the next request -- it has drained
            // the response body -- or errors (a dropped/half-read body, or a
            // dead connection), in which case the sender drops and closes it.
            if !sender.is_ready() && poll_fn(|cx| sender.poll_ready(cx)).await.is_err() {
                return;
            }
            if !should_park {
                // Connection: close, or a pool that does not pool -> the
                // body drained, now close.
                return;
            }
            if let Some(inner) = inner.upgrade()
                && inner.generation.load(Ordering::Relaxed) == gen_id
            {
                let now = Instant::now();
                let entry = IdleH1 {
                    sender,
                    stats,
                    info,
                    proxied,
                    parked_at: now,
                };
                // The generation is looked at again under the idle lock: a
                // destroy that landed since the look above is not undone.
                if inner.park(key, entry, now, gen_id) {
                    inner.ensure_reaper();
                }
            }
        });
    }

    /// After a failed send: an h1 connection's sender drops (closing it); an h2
    /// connection is evicted if the failure closed it, so a retry re-dials.
    fn on_failure(&self, sender: Proto, is_h2: bool, key: &PoolKey) {
        if is_h2
            && let Proto::H2(sender) = &sender
            && sender.is_closed()
        {
            let mut map = self.inner.h2.lock().unwrap_or_else(|e| e.into_inner());
            if map.get(key).is_some_and(|e| e.sender.is_closed()) {
                map.remove(key);
            }
        }
        // h1: dropping `sender` here closes the connection.
    }
}

impl PoolInner {
    /// `key`'s origin closed a connection right after answering on it.
    fn saw_an_early_close(&self, key: &PoolKey) {
        let mut marked = self.closes_early.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        // Kept small: the marks that have run out go when one is added.
        marked.retain(|_, until| *until > now);
        marked.insert(key.clone(), now + DISTRUST);
        // A marked origin is not proven: it pays the gate again until it has
        // shown, twice over, that it keeps parked connections alive.
        self.fresh_proven
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }

    /// A parked h1 connection was found still open [`SETTLE`] after it was
    /// parked: the origin keeps parked connections alive. Counted up to
    /// [`FRESH_PROOFS`], at which point the origin stops paying
    /// [`FRESH_GATE`] at checkout for a request that may be resent. A marked
    /// origin earns no proof: it keeps paying the gate while it is
    /// distrusted, and starts from zero once the mark runs out.
    ///
    /// Locks: `closes_early` then `fresh_proven`, the order
    /// [`PoolInner::saw_an_early_close`] takes them in, so a mark and a
    /// proof never interleave (the check and the increment are atomic
    /// against a mark). Callers hold no other pool lock.
    fn note_reuse_success(&self, key: &PoolKey) {
        let marked = self.closes_early.lock().unwrap_or_else(|e| e.into_inner());
        if marked.get(key).is_some_and(|until| *until > Instant::now()) {
            return;
        }
        let mut counts = self.fresh_proven.lock().unwrap_or_else(|e| e.into_inner());
        let count = counts.entry(key.clone()).or_insert(0);
        *count = (*count).saturating_add(1).min(FRESH_PROOFS);
    }

    /// Whether `key`'s origin has reached [`FRESH_PROOFS`] settled parks and
    /// so skips [`FRESH_GATE`] for a request that may be resent.
    fn fresh_proven(&self, key: &PoolKey) -> bool {
        self.fresh_proven
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .is_some_and(|&count| count >= FRESH_PROOFS)
    }

    /// Park `entry`, the newest for `key`, or drop it (closing its
    /// connection) and say false.
    ///
    /// A marked origin's requests dial while what is parked settles (see
    /// [`SETTLE`]). Parking every one of those connections would leave the
    /// origin with as many as were opened in that time, where it had one;
    /// so one settles and the rest are dropped here.
    ///
    /// `generation` is the pool's when the connection was checked out. It is
    /// compared under the idle lock, which [`Pool::destroy`] takes to clear
    /// the list after it has bumped the generation: a connection from before
    /// a destroy is dropped here however the two interleave, where a check
    /// made before the lock could pass and park it after the clear.
    fn park(&self, key: PoolKey, entry: IdleH1, now: Instant, generation: u64) -> bool {
        // Read before the idle lock: the two are never held together.
        let marked = self.closes_early(&key, now);
        let mut map = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if self.generation.load(Ordering::Relaxed) != generation {
            return false;
        }
        if marked
            && map
                .get(&key)
                .and_then(|deque| deque.back())
                .is_some_and(|newest| newest.settling(now))
        {
            return false;
        }
        map.entry(key).or_default().push_back(entry);
        true
    }

    /// Keep `entry` as `key`'s multiplexed h2 connection, or keep nothing and
    /// say false: the h2 side of [`PoolInner::park`]. `generation` is the
    /// pool's from before the connection was dialled, compared under the h2
    /// lock that [`Pool::destroy`] clears the map under after bumping it, so
    /// a connection dialled across a destroy never lands in the emptied pool.
    /// The request that dialled it still sends on its own sender.
    fn keep_h2(&self, key: PoolKey, entry: H2Entry, generation: u64) -> bool {
        let mut map = self.h2.lock().unwrap_or_else(|e| e.into_inner());
        if self.generation.load(Ordering::Relaxed) != generation {
            return false;
        }
        map.insert(key, entry);
        true
    }

    /// Whether `key`'s origin is still remembered for an early close.
    fn closes_early(&self, key: &PoolKey, now: Instant) -> bool {
        self.closes_early
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .is_some_and(|until| *until > now)
    }

    /// Spawn the idle reaper the first time a connection is parked or an h2
    /// one kept: one task per pool that drops expired or dead idle entries
    /// (and closed h2 ones, which never expire) and self-cancels when the
    /// pool is gone. Lazy skip-on-checkout handles the rest.
    ///
    /// It wakes when the oldest idle connection expires, not on a fixed tick:
    /// a tick of the timeout itself (hyper-util's) closed a connection parked
    /// just after a tick only at the tick after next, up to twice the timeout
    /// after it went idle.
    fn ensure_reaper(self: &Arc<Self>) {
        let Some(timeout) = self.idle_timeout else {
            return;
        };
        if self.reaper_started.swap(true, Ordering::Relaxed) {
            return;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut wait = timeout;
            loop {
                tokio::time::sleep(wait.max(MIN_REAP_TICK)).await;
                match weak.upgrade() {
                    Some(inner) => wait = inner.clear_expired(timeout),
                    None => break,
                }
            }
        });
    }

    /// Drop the idle connections that have been idle for `timeout` and the
    /// dead ones, and return how long until the next one left expires
    /// (`timeout` when none is idle: one parked from now on expires no
    /// sooner). Dead is [`IdleH1::is_dead`], what a checkout drops: a TLS
    /// connection whose peer sent close_notify with its answer goes here too.
    /// An h2 entry has no idle expiry -- an idle `allowH2` session stays open
    /// in node too (docs/node-divergences.md) -- and goes once it is closed.
    fn clear_expired(&self, timeout: Duration) -> Duration {
        let now = Instant::now();
        let mut next = timeout;
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        idle.retain(|_, deque| {
            deque.retain(|entry| match idle_left(timeout, now, entry.parked_at) {
                Some(left) if !entry.is_dead() => {
                    next = next.min(left);
                    true
                }
                _ => false,
            });
            !deque.is_empty()
        });
        let live_keys: HashSet<PoolKey> = idle
            .iter()
            .filter(|(_, deque)| !deque.is_empty())
            .map(|(key, _)| key.clone())
            .collect();
        drop(idle);
        let mut h2 = self.h2.lock().unwrap_or_else(|e| e.into_inner());
        h2.retain(|_, entry| !entry.sender.is_closed());
        drop(h2);
        // The two per-origin maps are pruned on the same pass as the idle
        // entries: a mark that has run out says nothing, and a proof only
        // means something while the origin has a parked connection to skip
        // the gate for. Without this a long-lived runtime keeps one entry
        // per origin ever contacted.
        self.closes_early
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, until| *until > now);
        self.fresh_proven
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|key, _| live_keys.contains(key));
        next
    }
}

/// How long a connection parked at `parked_at` may stay idle after `now`;
/// `None` once it has been idle for `timeout`.
fn idle_left(timeout: Duration, now: Instant, parked_at: Instant) -> Option<Duration> {
    timeout
        .checked_sub(now.saturating_duration_since(parked_at))
        .filter(|left| !left.is_zero())
}

/// Settles once the h1 connection a response came on is done with it: parked
/// in the pool for the next request, or closed. The fetch loop waits for it
/// between a 3xx and the hop it follows with, so that hop finds the
/// connection idle whenever it can be reused, every time: parking runs on a
/// task of its own, and without the wait the hop raced it (and, on a hooked
/// route, called the hook for a connection it then opened only some of the
/// time). It settles promptly -- the response is dropped first, so the
/// connection either re-arms at once (an empty body) or closes.
#[derive(Clone)]
pub(crate) struct Released(tokio::sync::watch::Receiver<()>);

impl Released {
    pub(crate) async fn settled(mut self) {
        // The task holds the sender and never sends: `changed` returns once
        // it is dropped.
        let _ = self.0.changed().await;
    }
}

/// Why a checkout produced no connection.
enum Checkout {
    /// The dial failed.
    Failed(BoxError),
    /// A hooked pool has no idle connection for the authority and no hook
    /// answer to open one with.
    NeedsLookup(NeedsLookup),
}

/// A checked-out connection, ready for one request.
struct Conn {
    proto: Proto,
    /// This attempt's stats copy (its `read` baseline snapshotted at checkout).
    stats: ConnStats,
    info: ConnInfo,
    proxied: bool,
    is_h2: bool,
    key: PoolKey,
    /// An h1 connection taken from the pool: how long it had been parked.
    /// `None` for one just opened, and for h2.
    parked_for: Option<Duration>,
}

enum Proto {
    /// An owned h1 sender and the pool's stats copy to re-park it with.
    H1(H1Sender, ConnStats),
    /// A clone of the origin's multiplexed h2 sender.
    H2(H2Sender),
}

/// What one `try_send_request` produced, with the sender handed back so the
/// caller can park it (`Ok`) or drop / evict it (failure).
enum SendResult {
    Ok(Response<Incoming>, Proto),
    /// The request was handed back unsent (`take_message`): safe to re-dial.
    Unsent(Request<ReqBody>, hyper::Error, Proto),
    /// The error came after bytes were on the wire: for `send.rs` to classify.
    Sent(hyper::Error, Proto),
}

/// Send one request on a checked-out connection, handing the sender back so the
/// caller can park (`Ok`), drop, or evict it. `try_send_request` (never
/// `send_request`) is the only call that returns the request unsent.
async fn send_on(proto: Proto, req: Request<ReqBody>) -> SendResult {
    match proto {
        Proto::H1(mut sender, stats) => match sender.try_send_request(req).await {
            Ok(response) => SendResult::Ok(response, Proto::H1(sender, stats)),
            Err(mut err) => match err.take_message() {
                Some(returned) => {
                    SendResult::Unsent(returned, err.into_error(), Proto::H1(sender, stats))
                }
                None => SendResult::Sent(err.into_error(), Proto::H1(sender, stats)),
            },
        },
        Proto::H2(mut sender) => match sender.try_send_request(req).await {
            Ok(response) => SendResult::Ok(response, Proto::H2(sender)),
            Err(mut err) => match err.take_message() {
                Some(returned) => SendResult::Unsent(returned, err.into_error(), Proto::H2(sender)),
                None => SendResult::Sent(err.into_error(), Proto::H2(sender)),
            },
        },
    }
}

/// A request that produced no response, plus the two signals `send.rs`'s
/// stale-resend is gated on. Handed back boxed ([`Pool::request`]), and kept
/// so inside [`super::SendError`]: the connection's [`ConnInfo`] and the
/// unsent request make it about 500 bytes, which every `Result` it rides in
/// would otherwise carry (clippy's `result_large_err`).
pub(crate) struct PoolFail {
    pub(crate) error: PoolError,
    pub(crate) reused: bool,
    pub(crate) response_started: bool,
    /// The connection the request went out on; `None` when none was had.
    pub(crate) conn: Option<ConnInfo>,
    /// The request, unsent, when the failure is a [`NeedsLookup`]: the
    /// caller sends it again once the hook has answered (a streamed body
    /// cannot be built twice).
    pub(crate) returned: Option<Request<ReqBody>>,
}

/// The transport's send error, in place of `hyper_util::client::legacy::Error`.
/// Its `source()` reproduces the whole chain the send path classifies: a
/// connect failure boxes the connector's error (a `ConnectError`, a
/// `HandshakeFailed`/`io::Error` for TLS, `NoProtocolsAvailable`, a
/// `TlsSetupError`); a dispatch failure carries the `hyper::Error` (an
/// `is_incomplete_message`, or an `h2::Error` reachable through it).
#[derive(Debug)]
pub struct PoolError {
    kind: PoolErrorKind,
}

#[derive(Debug)]
enum PoolErrorKind {
    Connect(BoxError),
    Send(hyper::Error),
    /// The body failed before the head went out ([`HeadAwaitsBody`]).
    Body(BoxError),
}

impl PoolError {
    fn connect(error: BoxError) -> PoolError {
        PoolError {
            kind: PoolErrorKind::Connect(error),
        }
    }

    fn send(error: hyper::Error) -> PoolError {
        PoolError {
            kind: PoolErrorKind::Send(error),
        }
    }

    fn body(error: BoxError) -> PoolError {
        PoolError {
            kind: PoolErrorKind::Body(error),
        }
    }
}

impl std::fmt::Display for PoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.kind {
            PoolErrorKind::Connect(_) => f.write_str("error connecting for url"),
            PoolErrorKind::Send(_) | PoolErrorKind::Body(_) => {
                f.write_str("error sending request for url")
            }
        }
    }
}

impl std::error::Error for PoolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            PoolErrorKind::Connect(error) => Some(&**error),
            PoolErrorKind::Send(error) => Some(error),
            PoolErrorKind::Body(error) => Some(&**error),
        }
    }
}

/// The pool key for a request URI: `(scheme, authority)`, as written, and the
/// ALPN offer for an https one.
fn pool_key(uri: &Uri, alpn: Alpn) -> Option<PoolKey> {
    let scheme = uri.scheme()?;
    let alpn = if *scheme == Scheme::HTTPS {
        alpn
    } else {
        Alpn::None
    };
    Some((scheme.clone(), uri.authority()?.clone(), alpn))
}

/// `scheme://authority/` -- the dst the connector dials for `key` (hyper-util's
/// `domain_as_uri`).
fn domain_as_uri((scheme, authority, _): &PoolKey) -> Uri {
    Uri::builder()
        .scheme(scheme.clone())
        .authority(authority.clone())
        .path_and_query("/")
        .build()
        .expect("scheme and authority make a valid uri")
}

/// `response` is a redirect the fetch loop follows with a hop whose method
/// -- `method`, kept under `rules` -- is not idempotent (#155): a POST that a
/// 307 or 308 sends on, say. Such a hop never goes out on the connection the
/// 3xx came on, which is then not pooled. A server that answers with a 3xx
/// often closes the connection right behind it, and the hop, sent at once,
/// could be written into that close before its FIN arrived: a request oam
/// may not send twice (RFC 9110 s9.2.2), so the fetch failed where node's,
/// whose event loop reads the FIN before it writes, succeeds. The hop dials
/// a connection of its own instead -- a cost on this path alone; a hop that
/// may be resent (a GET, or the GET a 302 turns a POST into) still takes
/// the pooled connection, and the one resend covers it.
fn retires_for_the_hop(response: &Response<Incoming>, method: &Method, rules: Rules) -> bool {
    let status = response.status().as_u16();
    redirect::follows_status(status, rules)
        && response.headers().contains_key(http::header::LOCATION)
        && !redirect::rewrites_to_get(status, method, rules)
}

/// Does the header map carry `Connection: close`? Asked of a response by
/// the pool and of a request by the transport (`send_following`).
pub(super) fn says_close(headers: &http::HeaderMap) -> bool {
    headers
        .get_all(http::header::CONNECTION)
        .iter()
        .any(|value| {
            value.to_str().is_ok_and(|value| {
                value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("close"))
            })
        })
}

/// Rewrite the request URI for the connection it goes out on, exactly as
/// hyper-util does. An h2 request keeps its absolute URI, from which the h2
/// layer builds `:authority`; hyper-util rewrites only h1. Over h1: CONNECT
/// keeps only the authority; an http request through a proxy keeps the absolute
/// form; everything else is stripped to origin form.
fn rewrite_request_uri(uri: &mut Uri, is_h2: bool, proxied: bool, is_connect: bool) {
    if is_h2 {
        return;
    }
    if is_connect {
        authority_form(uri);
    } else if proxied {
        // absolute_form: the URI already carries scheme + authority.
    } else {
        origin_form(uri);
    }
}

/// Add the `Host` header from the request's authority if it has none, as
/// hyper-util's `set_host` did before it stripped the authority to origin form
/// (h1 only; an h2 request carries `:authority` and no `Host`). `prepare.rs`
/// relies on this -- a redirect hop is built without a `Host`.
fn set_host_header(req: &mut Request<ReqBody>, is_h2: bool) {
    if is_h2 || req.headers().contains_key(http::header::HOST) {
        return;
    }
    let uri = req.uri().clone();
    let Some(hostname) = uri.host() else {
        return;
    };
    let value = match non_default_port(&uri) {
        Some(port) => format!("{hostname}:{port}"),
        None => hostname.to_string(),
    };
    if let Ok(header) = http::HeaderValue::from_str(&value) {
        req.headers_mut().insert(http::header::HOST, header);
    }
}

/// The URI's port unless it is the scheme's default (hyper-util's
/// `get_non_default_port`), so a `Host` header omits `:80` / `:443`.
fn non_default_port(uri: &Uri) -> Option<u16> {
    let port = uri.port_u16()?;
    let secure = matches!(uri.scheme_str(), Some("https" | "wss"));
    match (port, secure) {
        (443, true) | (80, false) => None,
        _ => Some(port),
    }
}

fn origin_form(uri: &mut Uri) {
    let path = match uri.path_and_query() {
        Some(path) if path.as_str() != "/" => {
            let mut parts = Parts::default();
            parts.path_and_query = Some(path.clone());
            Uri::from_parts(parts).expect("a path is a valid uri")
        }
        _ => Uri::default(),
    };
    *uri = path;
}

fn authority_form(uri: &mut Uri) {
    if let Some(authority) = uri.authority() {
        let mut parts = Parts::default();
        parts.authority = Some(authority.clone());
        *uri = Uri::from_parts(parts).expect("an authority is a valid uri");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reaper closes an idle connection when its timeout is up, wherever
    /// its park fell between the reaper's passes. With a fixed tick of the
    /// timeout, a connection parked just after a tick lived to the tick
    /// after next: a connection parked `x` timeouts after the first (whose
    /// park started the reaper) stayed idle `2 - x` of them.
    ///
    /// The second connection is parked 0.2 timeouts after the first, so that
    /// tick would close it 1.8 timeouts after its answer where the reaper
    /// closes it at 1.0. The upper bound sits between the two with real time
    /// to spare (700 ms): the close is measured across a sleep, a 2-worker
    /// runtime and the origin's read loop, and a loaded host stretches all
    /// three. Not being early is the other half, and no load can break it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_reaper_closes_an_idle_connection_at_its_timeout() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        const TIMEOUT: Duration = Duration::from_millis(1000);
        // An origin whose connections answer one request, keep alive, and
        // report how long after the answer the client closed them.
        async fn origin(closed: tokio::sync::mpsc::UnboundedSender<Duration>) -> u16 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let closed = closed.clone();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 4096];
                        let mut head = Vec::new();
                        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                            let n = stream.read(&mut buf).await.unwrap();
                            assert!(n > 0, "closed before the request");
                            head.extend_from_slice(&buf[..n]);
                        }
                        stream
                            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                            .await
                            .unwrap();
                        let answered = Instant::now();
                        while stream.read(&mut buf).await.unwrap_or(0) > 0 {}
                        let _ = closed.send(answered.elapsed());
                    });
                }
            });
            port
        }
        let (closed_tx, mut closed_rx) = tokio::sync::mpsc::unbounded_channel();
        // Two origins, so the second request opens a connection of its own.
        let first = origin(closed_tx.clone()).await;
        let second = origin(closed_tx).await;
        let pool = Pool::new(
            OamConnector {
                shared: Arc::new(super::super::connector::Shared {
                    tls: super::super::TlsSource::Unavailable("not used".into()),
                    proxy: None,
                    user_agent: http::HeaderValue::from_static("oam-test"),
                }),
                via: super::super::connector::Via::Pooled,
            },
            Some(TIMEOUT),
        );
        let get = |port: u16| {
            let pool = pool.clone();
            async move {
                let mut req = Request::new(super::super::transport::empty_body());
                *req.uri_mut() = format!("http://127.0.0.1:{port}/").parse().unwrap();
                let dial = Dial {
                    connect_timeout: None,
                    alpn: Alpn::default(),
                    attempt_timeout: Duration::from_millis(250),
                    pin: None,
                    dns_order: crate::dns::ResultOrder::Verbatim,
                    tls_range: super::super::TlsRange::Both,
                };
                let response = pool.request(req, false, dial, None).await.ok().unwrap();
                let released = response.extensions().get::<Released>().cloned().unwrap();
                http_body_util::BodyExt::collect(response.into_body())
                    .await
                    .unwrap();
                released.settled().await;
            }
        };
        get(first).await;
        tokio::time::sleep(TIMEOUT * 2 / 10).await;
        get(second).await;
        for _ in 0..2 {
            let idle = tokio::time::timeout(TIMEOUT * 3, closed_rx.recv())
                .await
                .expect("an idle connection was never closed")
                .unwrap();
            assert!(
                idle >= TIMEOUT - Duration::from_millis(50)
                    && idle < TIMEOUT + Duration::from_millis(700),
                "an idle connection closed {idle:?} after its answer; the timeout is {TIMEOUT:?}"
            );
        }
    }

    /// The idle rule the reaper and a checkout share: a connection may stay
    /// idle for the timeout and no longer, and what is left of it is what
    /// the reaper sleeps for -- so a connection closes at the timeout, not
    /// up to a whole tick after it.
    #[test]
    fn an_idle_connection_expires_at_the_timeout() {
        let timeout = Duration::from_secs(90);
        let parked = Instant::now();
        assert_eq!(idle_left(timeout, parked, parked), Some(timeout));
        assert_eq!(
            idle_left(timeout, parked + Duration::from_secs(89), parked),
            Some(Duration::from_secs(1))
        );
        assert_eq!(idle_left(timeout, parked + timeout, parked), None);
        assert_eq!(
            idle_left(timeout, parked + Duration::from_secs(175), parked),
            None
        );
        // A clock read before the park (another thread's `now`) is not idle
        // time.
        assert_eq!(
            idle_left(timeout, parked, parked + Duration::from_secs(1)),
            Some(timeout)
        );
    }

    /// #155: the checkout waits out [`FRESH_GATE`] before handing a
    /// just-parked entry to a request that must pay it. Three guards: the
    /// constant must stay at a swept window (zeroed, it pins nothing); the
    /// measured wait must cover the window's half, which a checkout that
    /// stopped sleeping misses by hundreds of microseconds; and the wait is
    /// asserted only when the pop's own age measurement ([`Conn::parked_for`])
    /// says the entry was young enough for the armed wait to cover the floor
    /// -- a host that descheduled the test past the window expires the gate
    /// before the checkout runs, the measurement is inadmissible, and a fresh
    /// entry is parked for a retry (twice; past that the run is
    /// inconclusive, noted, not failing).
    ///
    /// The entry measured here is the PROBE-LESS kind a unit test pushes
    /// (`ConnStats::new()`, no `peek` handle) -- TLS connections and
    /// hand-built entries are the pool's `PeerProbe::Unknown` case, which
    /// keeps the time gate. A dialled plain-TCP connection pays the same
    /// gate while its origin is unproven, whatever the socket probe says:
    /// `a_plain_tcp_checkout_on_an_unproven_origin_still_pays_the_fresh_gate`
    /// below covers it. The probe's `Alive` answer does not skip the wait --
    /// it cannot see a FIN still in flight.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_just_parked_entry_delays_the_checkout_by_the_fresh_gate() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        // A live origin that answers EVERY request on a connection with a 200
        // and keeps it open (keep-alive): both requests ride one connection,
        // and its entry parks after each body drains.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    loop {
                        // Read one request head (a GET carries no body).
                        let mut head = Vec::new();
                        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                            let Ok(n) = stream.read(&mut buf).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            head.extend_from_slice(&buf[..n]);
                            // Only this test's client asks here, but an
                            // unbounded head buffer is a shape to refuse
                            // rather than trust.
                            if head.len() > 64 * 1024 {
                                return;
                            }
                        }
                        // Answer it; the loop keeps the connection alive for
                        // the next one until the client closes.
                        if stream
                            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        let pool = Pool::new(
            OamConnector {
                shared: Arc::new(super::super::connector::Shared {
                    tls: super::super::TlsSource::Unavailable("not used".into()),
                    proxy: None,
                    user_agent: http::HeaderValue::from_static("oam-test"),
                }),
                via: super::super::connector::Via::Pooled,
            },
            Some(Duration::from_secs(90)),
        );
        let dial = || Dial {
            connect_timeout: None,
            alpn: Alpn::default(),
            attempt_timeout: Duration::from_millis(250),
            pin: None,
            dns_order: crate::dns::ResultOrder::Verbatim,
            tls_range: super::super::TlsRange::Both,
        };
        let uri: Uri = format!("http://127.0.0.1:{port}/").parse().unwrap();
        let get = || {
            let mut req = Request::new(super::super::transport::empty_body());
            *req.uri_mut() = uri.clone();
            req
        };
        // First request: opens the connection; its response parks it. Every
        // await is bounded: a regression here must fail, not hang the suite.
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            pool.request(get(), false, dial(), None),
        )
        .await
        .expect("the first request timed out")
        .unwrap_or_else(|e| panic!("first request failed: {}", e.error));
        let released = response.extensions().get::<Released>().cloned().unwrap();
        http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap();
        // The entry is just parked. Measure the checkout DIRECTLY, not
        // through a whole request (whose debug round trip exceeds the 1ms
        // window): `reuse_h1` is what sleeps.
        released.settled().await;
        let key = pool_key(&uri, Alpn::default()).unwrap();
        // The wait can only be asserted on an entry whose age at the pop let
        // `fresh_delay` arm a delay covering the floor: on a descheduled
        // host the gate expires BEFORE the checkout runs (measured in the
        // v0.24.0 gate: young_wait 9.458us with a baseline of 11.208us -- a
        // popped entry past the gate is handed out faster than the no-wait
        // pop, which is correct pool behavior, not a missing wait). One
        // attempt, then at most two re-parked retries; past that the run is
        // inconclusive, noted, not failing. A re-parked entry is still
        // admissible: the age is stamped at the pop and the delay deadline
        // derives from it, on one monotonic clock, so age <= floor means
        // the armed wait covered the floor -- `parked_for` (pool.rs) is the
        // only measurement that shares the wait's clock.
        let mut young_wait = None;
        let mut ages = Vec::new();
        for attempt in 0..3 {
            let started = Instant::now();
            // `may_resend = false` (a POST): the one kind of request that
            // pays the gate whatever the socket probe says, so this test
            // keeps measuring the time gate itself.
            let mut young = pool.reuse_h1(&key, false).await;
            let waited = started.elapsed();
            let age = young
                .as_ref()
                .and_then(|conn| conn.parked_for)
                .expect("the parked entry must be available to the checkout");
            ages.push(age);
            if age <= FRESH_GATE / 2 {
                young_wait = Some(waited);
                break;
            }
            let (sender, stats) = match young.take().map(|conn| conn.proto) {
                Some(Proto::H1(sender, stats)) => (sender, stats),
                _ => unreachable!("an h1 pop is an h1 Conn"),
            };
            if attempt == 2 {
                break;
            }
            // Park the connection again with a fresh timestamp so the retry
            // pops an entry young enough for the gate to be applicable. The
            // pool removed the empty key entry when it handed the
            // connection over; this puts it back under the lock, exactly
            // where the release path leaves it.
            pool.inner
                .idle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(key.clone())
                .or_default()
                .push_back(IdleH1 {
                    sender,
                    stats,
                    info: ConnInfo::default(),
                    proxied: false,
                    parked_at: Instant::now(),
                });
        }
        // An inadmissible measurement (the host expired the window before
        // the checkout ran, three times) is inconclusive: note it, do not
        // fail. The gate's job is to catch a REMOVED wait, which it does on
        // any host schedulable enough to run a 1ms wait at all (see the
        // mutation history in the doc comment).
        let young_wait = match young_wait {
            Some(waited) => Some(waited),
            None => {
                eprintln!(
                    "note: the fresh-gate wait could not be measured on this host (the \
                     entry's age at every pop reached the {:?} window before the \
                     checkout ran: {ages:?}); the run is inconclusive, not failing",
                    FRESH_GATE,
                );
                None
            }
        };
        // Park a second connection for the baseline pop: request 2 dials
        // fresh (the young pop already took the parked entry).
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            pool.request(get(), false, dial(), None),
        )
        .await
        .expect("the second request timed out")
        .unwrap_or_else(|e| panic!("second request failed: {}", e.error));
        let released = response.extensions().get::<Released>().cloned().unwrap();
        http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap();
        released.settled().await;
        // Baseline: the same pop path once the entry is past the gate.
        tokio::time::sleep(FRESH_GATE * 2).await;
        let old = pool.reuse_h1(&key, true).await;
        assert!(
            old.is_some(),
            "the second parked entry must be available to the checkout once the gate is past"
        );
        // The gate stays at a swept window (>=250us; the 2026-12-18 re-sweep
        // set 250us as the floor, and 0 reproduced the #155 gap in the
        // original sweep). A constant dropped below the floor fails here, not
        // on an expectation derived from the same constant it would be
        // testing.
        assert!(
            FRESH_GATE >= Duration::from_micros(250),
            "FRESH_GATE must stay at a swept window of at least 250us (the 2026-12-18 \
             re-sweep's floor; the original sweep measured 0 at the #155 gap), got {FRESH_GATE:?}"
        );
        // And the checkout must actually sleep the window out -- on an
        // admissible measurement only (see the retry loop above). The first
        // form, `young_wait >= gate - phase - baseline`, was exact on paper
        // and a coin flip on a host (measured over 25 runs the slack spanned
        // -66 us to +84 us); the 500us-floor version then died the other way
        // in the v0.24.0 gate: the host expired the window before the
        // checkout ran, and the 9.458us handout that failed it is correct
        // pool behavior for an entry popped past the gate.
        if let Some(young_wait) = young_wait {
            assert!(
                young_wait >= FRESH_GATE / 2,
                "the checkout waited only {young_wait:?}, short of the {:?} floor \
                 (FRESH_GATE {FRESH_GATE:?}): the freshness wait did not run",
                FRESH_GATE / 2,
            );
        }
    }

    /// A marker error the send path's classifiers look for, to prove
    /// `PoolError::source()` reproduces the chain `find_in_chain` walks. The
    /// connector's real errors (`ConnectError`, `HandshakeFailed`,
    /// `NoProtocolsAvailable`, `TlsSetupError`) reach the send path the same
    /// way, exercised end to end by `tests/http_client_transport.rs`.
    #[derive(Debug)]
    struct Marker;

    impl std::fmt::Display for Marker {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("marker")
        }
    }

    impl std::error::Error for Marker {}

    fn reaches<T: std::error::Error + 'static>(error: &(dyn std::error::Error + 'static)) -> bool {
        let mut current = Some(error);
        while let Some(e) = current {
            if e.downcast_ref::<T>().is_some() {
                return true;
            }
            current = e.source();
        }
        false
    }

    #[test]
    fn a_connect_pool_error_exposes_its_inner_error_to_the_classifiers() {
        let error = PoolError::connect(Box::new(Marker));
        assert!(
            reaches::<Marker>(&error),
            "PoolError::source() must reach the connector's error, or the send \
             path misclassifies a connect / TLS failure as a generic send error",
        );
    }

    #[test]
    fn a_just_parked_connection_waits_out_the_fresh_gate_and_an_old_one_does_not() {
        let window = Duration::from_micros(200);
        let parked_at = Instant::now();
        // Just parked: the wait is (nearly) the whole window.
        let delay = fresh_delay(parked_at, parked_at, window).expect("young entry waits");
        assert_eq!(delay, Duration::from_micros(200));
        // Half a window old: only the remainder.
        let delay = fresh_delay(parked_at, parked_at + Duration::from_micros(120), window)
            .expect("entry inside the window waits");
        assert_eq!(delay, Duration::from_micros(80));
        // Window-old (the steady-state reuse): no wait at all.
        assert_eq!(
            fresh_delay(parked_at, parked_at + Duration::from_micros(200), window),
            None
        );
        // A much older entry never waits -- and the subtraction must not
        // evaluate here at all (it would panic on underflow).
        assert_eq!(
            fresh_delay(parked_at, parked_at + Duration::from_secs(1), window),
            None
        );
    }

    /// A pool with a test-only connector (no TLS, no proxy) and the given
    /// idle timeout.
    fn test_pool(idle_timeout: Option<Duration>) -> Pool {
        Pool::new(
            OamConnector {
                shared: Arc::new(super::super::connector::Shared {
                    tls: super::super::TlsSource::Unavailable("not used".into()),
                    proxy: None,
                    user_agent: http::HeaderValue::from_static("oam-test"),
                }),
                via: super::super::connector::Via::Pooled,
            },
            idle_timeout,
        )
    }

    /// An h1 sender over a duplex pair, READY to send; drop the server end
    /// to make the connection task see EOF and the sender close. The ready
    /// await mirrors [`Pool::on_success`], which parks only after
    /// `poll_ready`: hyper reports an un-readied sender as closed, so a test
    /// that pushed one without waiting raced the connection task's first
    /// poll and saw its own entry as dead.
    async fn h1_sender() -> (H1Sender, tokio::io::DuplexStream) {
        use hyper_util::rt::TokioIo;
        let (client, server) = tokio::io::duplex(4096);
        let (mut sender, conn) = http1::handshake(TokioIo::new(client)).await.unwrap();
        tokio::spawn(conn);
        let _ = std::future::poll_fn(|cx| sender.poll_ready(cx)).await;
        (sender, server)
    }

    /// [`h1_sender`], plus a receiver that settles once the connection task
    /// has ended -- after which the sender reports closed. For a test that
    /// cannot hold the sender itself while it waits for the EOF to land.
    async fn h1_sender_watched() -> (
        H1Sender,
        tokio::io::DuplexStream,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        use hyper_util::rt::TokioIo;
        let (client, server) = tokio::io::duplex(4096);
        let (mut sender, conn) = http1::handshake(TokioIo::new(client)).await.unwrap();
        let (ended_tx, ended_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = conn.await;
            let _ = ended_tx.send(());
        });
        let _ = std::future::poll_fn(|cx| sender.poll_ready(cx)).await;
        (sender, server, ended_rx)
    }

    /// Push an entry onto `pool`'s idle list for `key`, exactly as
    /// [`Pool::on_success`] parks one.
    fn push_idle(pool: &Pool, key: &PoolKey, sender: H1Sender, parked_at: Instant) {
        pool.inner
            .idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.clone())
            .or_default()
            .push_back(IdleH1 {
                sender,
                stats: ConnStats::new(),
                info: ConnInfo::default(),
                proxied: false,
                parked_at,
            });
    }

    /// A dead sender over a duplex pair: its server end is gone and the
    /// connection task has seen the EOF.
    async fn dead_h1_sender() -> H1Sender {
        let (sender, server) = h1_sender().await;
        drop(server);
        for _ in 0..200 {
            if sender.is_closed() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(sender.is_closed(), "the sender never saw its EOF");
        sender
    }

    fn idle_count(pool: &Pool, key: &PoolKey) -> usize {
        pool.inner
            .idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .map_or(0, |deque| deque.len())
    }

    /// #312: a connection found closed right after it was parked marks its
    /// origin, and a marked origin is not handed a just-parked connection --
    /// which stays parked, to be reused once it has outlived [`SETTLE`].
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_origin_that_closed_early_is_not_handed_a_just_parked_connection() {
        let pool = test_pool(Some(Duration::from_secs(90)));
        let key = pool_key(&"http://gate.test/".parse().unwrap(), Alpn::default()).unwrap();
        let other = pool_key(&"http://gate.test:8081/".parse().unwrap(), Alpn::default()).unwrap();

        // Stamped ahead of the clock: the parked age saturates to zero, so
        // "just parked" holds however long this thread is descheduled.
        let just_parked = Instant::now() + Duration::from_secs(5);
        push_idle(&pool, &key, dead_h1_sender().await, just_parked);
        assert!(pool.reuse_h1(&key, true).await.is_none());
        assert!(pool.inner.closes_early(&key, Instant::now()));
        assert!(!pool.inner.closes_early(&other, Instant::now()));

        // Live and just parked: not handed out, not offered, and still
        // there -- at the front, with a second behind it.
        let uri: Uri = "http://gate.test/".parse().unwrap();
        let (sender, _keep) = h1_sender().await;
        let (second, _keep_second) = h1_sender().await;
        push_idle(&pool, &key, sender, just_parked);
        push_idle(&pool, &key, second, just_parked);
        assert!(pool.reuse_h1(&key, true).await.is_none());
        assert!(!pool.has_idle(&uri, Alpn::default()));
        assert_eq!(idle_count(&pool, &key), 2);
        pool.inner
            .idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&key)
            .unwrap()
            .pop_back();

        // The same entry once it has sat for SETTLE: handed out, and its
        // parked age goes with it.
        pool.inner
            .idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&key)
            .unwrap()[0]
            .parked_at = Instant::now() - SETTLE - Duration::from_millis(1);
        assert!(pool.has_idle(&uri, Alpn::default()));
        let conn = pool
            .reuse_h1(&key, true)
            .await
            .expect("a settled entry is reused");
        assert!(conn.parked_for.is_some_and(|parked| parked >= SETTLE));
        assert_eq!(idle_count(&pool, &key), 0);

        // Another origin is untouched: its just-parked entry is handed out.
        let (sender, _keep_other) = h1_sender().await;
        push_idle(&pool, &other, sender, Instant::now());
        assert!(pool.reuse_h1(&other, true).await.is_some());
    }

    fn idle_entry(sender: H1Sender, parked_at: Instant) -> IdleH1 {
        IdleH1 {
            sender,
            stats: ConnStats::new(),
            info: ConnInfo::default(),
            proxied: false,
            parked_at,
        }
    }

    /// #312: a marked origin parks one settling connection and drops the
    /// rest, so the requests that dial while it settles do not leave it a
    /// connection each. An unmarked origin parks them all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_marked_origin_parks_one_settling_connection() {
        let pool = test_pool(Some(Duration::from_secs(90)));
        let key = pool_key(&"http://gate.test/".parse().unwrap(), Alpn::default()).unwrap();
        let other = pool_key(&"http://gate.test:8081/".parse().unwrap(), Alpn::default()).unwrap();
        let mut keep = Vec::new();
        let mut live = async || {
            let (sender, server) = h1_sender().await;
            keep.push(server);
            sender
        };
        let now = Instant::now();
        let settled = now - SETTLE - Duration::from_millis(1);

        pool.inner.saw_an_early_close(&key);
        assert!(
            pool.inner
                .park(key.clone(), idle_entry(live().await, now), now, 0)
        );
        assert!(
            !pool
                .inner
                .park(key.clone(), idle_entry(live().await, now), now, 0)
        );
        assert_eq!(idle_count(&pool, &key), 1);

        // The one parked has settled: the next is parked behind it, and it
        // is that newest one, not the front, the one after is held to.
        pool.inner
            .idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&key)
            .unwrap()[0]
            .parked_at = settled;
        assert!(
            pool.inner
                .park(key.clone(), idle_entry(live().await, now), now, 0)
        );
        assert!(
            !pool
                .inner
                .park(key.clone(), idle_entry(live().await, now), now, 0)
        );
        assert_eq!(idle_count(&pool, &key), 2);

        assert!(
            pool.inner
                .park(other.clone(), idle_entry(live().await, now), now, 0)
        );
        assert!(
            pool.inner
                .park(other.clone(), idle_entry(live().await, now), now, 0)
        );
        assert_eq!(idle_count(&pool, &other), 2);
    }

    /// A connection checked out before [`Pool::destroy`] is not parked after
    /// it: the park compares the generation under the idle lock the destroy
    /// clears the list under, so no interleaving leaves the connection in a
    /// pool that was emptied. One checked out since parks as before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connection_from_before_a_destroy_is_not_parked() {
        let pool = test_pool(Some(Duration::from_secs(90)));
        let key = pool_key(&"http://gate.test/".parse().unwrap(), Alpn::default()).unwrap();
        let before = pool.inner.generation.load(Ordering::Relaxed);
        let (stale, _keep_stale) = h1_sender().await;
        pool.destroy();
        let now = Instant::now();
        assert!(
            !pool
                .inner
                .park(key.clone(), idle_entry(stale, now), now, before)
        );
        assert_eq!(idle_count(&pool, &key), 0);

        let after = pool.inner.generation.load(Ordering::Relaxed);
        assert_ne!(before, after);
        let (fresh, _keep_fresh) = h1_sender().await;
        assert!(
            pool.inner
                .park(key.clone(), idle_entry(fresh, now), now, after)
        );
        assert_eq!(idle_count(&pool, &key), 1);
    }

    /// An h2 sender over a duplex pair whose server end h2 drives.
    async fn h2_sender() -> H2Sender {
        use hyper_util::rt::TokioIo;
        let (client, server) = tokio::io::duplex(65536);
        tokio::spawn(async move {
            if let Ok(mut conn) = h2::server::handshake(server).await {
                while conn.accept().await.is_some() {}
            }
        });
        let (sender, conn) = http2::handshake(TokioExecutor::new(), TokioIo::new(client))
            .await
            .unwrap();
        tokio::spawn(conn);
        sender
    }

    fn h2_entry(sender: H2Sender) -> H2Entry {
        H2Entry {
            sender,
            stats: ConnStats::new(),
            info: ConnInfo::default(),
            proxied: false,
        }
    }

    /// The h2 side of `a_connection_from_before_a_destroy_is_not_parked`: an
    /// h2 connection dialled across [`Pool::destroy`] is not kept in the pool
    /// the destroy emptied, and one dialled since is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_h2_connection_dialled_across_a_destroy_is_not_kept() {
        let pool = test_pool(Some(Duration::from_secs(90)));
        let key = pool_key(&"http://gate.test/".parse().unwrap(), Alpn::default()).unwrap();
        let h2_count = |pool: &Pool| {
            pool.inner
                .h2
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len()
        };
        let before = pool.inner.generation.load(Ordering::Relaxed);
        let stale = h2_entry(h2_sender().await);
        pool.destroy();
        assert!(!pool.inner.keep_h2(key.clone(), stale, before));
        assert_eq!(h2_count(&pool), 0);

        let after = pool.inner.generation.load(Ordering::Relaxed);
        assert_ne!(before, after);
        let fresh = h2_entry(h2_sender().await);
        assert!(pool.inner.keep_h2(key.clone(), fresh, after));
        assert_eq!(h2_count(&pool), 1);
    }

    /// A pool with no idle timeout (the supplied route's) keeps nothing of a
    /// connection it used: the connection is closed once its response has
    /// drained, with the pool still alive, and no entry is left behind that
    /// nothing would reuse or reap.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pool_that_does_not_pool_closes_a_connection_once_its_response_drains() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let mut head = Vec::new();
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).await.unwrap();
                assert!(n > 0, "closed before the request");
                head.extend_from_slice(&buf[..n]);
            }
            // Keep-alive, and nothing that asks for a close: only the pool
            // decides what happens to the connection.
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                .await
                .unwrap();
            while stream.read(&mut buf).await.unwrap_or(0) > 0 {}
            let _ = closed_tx.send(());
        });
        let pool = test_pool(None);
        let uri: Uri = format!("http://127.0.0.1:{port}/").parse().unwrap();
        let key = pool_key(&uri, Alpn::default()).unwrap();
        let mut req = Request::new(super::super::transport::empty_body());
        *req.uri_mut() = uri;
        let dial = Dial {
            connect_timeout: None,
            alpn: Alpn::default(),
            attempt_timeout: Duration::from_millis(250),
            pin: None,
            dns_order: crate::dns::ResultOrder::Verbatim,
            tls_range: super::super::TlsRange::Both,
        };
        // Every await is bounded: a regression must fail, not hang the suite.
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            pool.request(req, false, dial, None),
        )
        .await
        .expect("the request timed out")
        .unwrap_or_else(|e| panic!("the request failed: {}", e.error));
        let released = response.extensions().get::<Released>().cloned().unwrap();
        http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), released.settled())
            .await
            .expect("the connection was never released");
        assert_eq!(idle_count(&pool, &key), 0);
        // The pool is still alive here: the close is its own doing, not the
        // drop of the last sender with it.
        tokio::time::timeout(Duration::from_secs(10), closed_rx)
            .await
            .expect("the connection was never closed")
            .unwrap();
        drop(pool);
    }

    /// A connection this side closed -- JS destroyed its socket -- is
    /// dropped like any dead one and marks nothing: the origin did not
    /// close it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connection_closed_from_this_side_marks_nothing() {
        let pool = test_pool(Some(Duration::from_secs(90)));
        let key = pool_key(&"http://gate.test/".parse().unwrap(), Alpn::default()).unwrap();
        let entry = idle_entry(
            dead_h1_sender().await,
            Instant::now() + Duration::from_secs(5),
        );
        entry
            .stats
            .closed_here_flag()
            .store(true, Ordering::Release);
        pool.inner
            .idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.clone())
            .or_default()
            .push_back(entry);
        assert!(pool.reuse_h1(&key, true).await.is_none());
        assert_eq!(idle_count(&pool, &key), 0);
        assert!(!pool.inner.closes_early(&key, Instant::now()));
    }

    /// A connection found dead long after it was parked says nothing about
    /// how its origin closes -- an idle timeout does that -- and marks
    /// nothing; and a mark runs out after [`DISTRUST`].
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_close_right_after_parking_marks_an_origin_and_the_mark_runs_out() {
        let pool = test_pool(Some(Duration::from_secs(90)));
        let key = pool_key(&"http://gate.test/".parse().unwrap(), Alpn::default()).unwrap();
        let long_ago = Instant::now() - SETTLE - Duration::from_millis(1);
        push_idle(&pool, &key, dead_h1_sender().await, long_ago);
        assert!(pool.reuse_h1(&key, true).await.is_none());
        assert!(!pool.inner.closes_early(&key, Instant::now()));

        pool.inner.saw_an_early_close(&key);
        let now = Instant::now();
        assert!(pool.inner.closes_early(&key, now));
        assert!(
            pool.inner
                .closes_early(&key, now + DISTRUST - Duration::from_secs(1))
        );
        assert!(
            !pool
                .inner
                .closes_early(&key, now + DISTRUST + Duration::from_secs(1))
        );
    }

    /// #155's mechanism at its exact point: the entry is alive when the
    /// checkout pops it and enters the gate wait, and its connection sees
    /// EOF DURING that wait. The re-check after the sleep must drop it.
    /// Polled by hand with a noop waker so the close lands precisely inside
    /// the wait rather than wherever a scheduler would put it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fin_landing_during_the_gate_wait_drops_the_entry() {
        use std::task::{Context, Poll, Waker};
        fn poll_once<F: Future + ?Sized>(fut: std::pin::Pin<&mut F>) -> Poll<F::Output> {
            fut.poll(&mut Context::from_waker(Waker::noop()))
        }

        let (sender, server, ended) = h1_sender_watched().await;
        let pool = test_pool(Some(Duration::from_secs(90)));
        let key = pool_key(&"http://gate.test/".parse().unwrap(), Alpn::default()).unwrap();
        // Stamped ahead of the clock: the parked age saturates to zero, so
        // the entry is "just parked" however long this thread is descheduled
        // before the first poll, and the gate waits its whole window.
        push_idle(&pool, &key, sender, Instant::now() + Duration::from_secs(5));
        let mut checkout = Box::pin(pool.reuse_h1(&key, true));
        assert!(
            poll_once(checkout.as_mut()).is_pending(),
            "a just-parked live entry must enter the gate wait, not be handed out"
        );
        // The server FINs mid-wait: the connection task observes the EOF and
        // its sender closes while the checkout sleeps. Waited for, not slept
        // on: the checkout is not polled again until the sender is closed.
        drop(server);
        tokio::time::timeout(Duration::from_secs(5), ended)
            .await
            .expect("the connection task never saw its EOF")
            .unwrap();
        // The gate's own window has passed too.
        tokio::time::sleep(Duration::from_millis(20)).await;
        // A bounded poll loop, not one poll: after the gate's sleep the
        // checkout runs `yield_now`, which yields Pending exactly once under
        // a noop waker, and a single poll would report that Pending instead
        // of reaching the post-wait re-check.
        let mut outcome = "pending"; // neither branch reached in 8 polls
        for _ in 0..8 {
            match poll_once(checkout.as_mut()) {
                Poll::Ready(None) => {
                    outcome = "dropped";
                    break;
                }
                Poll::Ready(Some(_)) => {
                    outcome = "handed out";
                    break;
                }
                Poll::Pending => tokio::task::yield_now().await,
            }
        }
        assert_eq!(
            outcome, "dropped",
            "the entry whose FIN landed during the wait must be dropped, not handed out"
        );
        assert!(
            pool.inner.closes_early(&key, Instant::now()),
            "a close during the gate wait marks the origin (#312)"
        );
    }

    /// An origin that has proven (two parked connections still open
    /// [`SETTLE`] after parking) it keeps parked connections alive is handed a
    /// just-parked entry without the [`FRESH_GATE`] wait -- for a request that
    /// may be resent. A request that may not (`POST`) pays the gate either
    /// way; a marked origin earns no proof, an early close takes the proof
    /// back, and a never-seen origin still waits. Evidence is taken only from
    /// a parked entry that survived its [`SETTLE`], never from a response head
    /// and never from the socket probe (`PeerProbe::Alive` cannot see a FIN
    /// still in flight). Proof skips only the WAIT: the probe's `Closed`
    /// drops the entry for every checkout, a proven origin's included.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_proven_origin_skips_the_fresh_gate_and_an_early_close_takes_the_proof_back() {
        use std::task::{Context, Poll, Waker};
        fn poll_once<F: Future + ?Sized>(fut: std::pin::Pin<&mut F>) -> Poll<F::Output> {
            fut.poll(&mut Context::from_waker(Waker::noop()))
        }
        let pool = test_pool(Some(Duration::from_secs(90)));
        let key = pool_key(&"http://gate.test/".parse().unwrap(), Alpn::default()).unwrap();
        let other = pool_key(&"http://gate.test:8081/".parse().unwrap(), Alpn::default()).unwrap();
        let settled = || Instant::now() - SETTLE - Duration::from_millis(1);
        let young = || Instant::now() + Duration::from_secs(5);
        assert!(
            !pool.inner.fresh_proven(&key),
            "a fresh origin starts unproven"
        );

        // A park that does NOT survive SETTLE proves nothing: found dead at
        // the checkout (the very close the gate covers), the origin is
        // marked, not proven.
        push_idle(&pool, &key, dead_h1_sender().await, young());
        assert!(pool.reuse_h1(&key, true).await.is_none());
        assert!(!pool.inner.fresh_proven(&key));
        assert!(pool.inner.closes_early(&key, Instant::now()));
        pool.inner.fresh_proven.lock().unwrap().clear();
        pool.inner.closes_early.lock().unwrap().remove(&key);

        // One settled survivor is one proof, not enough: the just-parked
        // entry still enters the wait.
        let (sender, _keep) = h1_sender().await;
        push_idle(&pool, &key, sender, settled());
        assert!(pool.reuse_h1(&key, true).await.is_some());
        assert_eq!(
            pool.inner.fresh_proven.lock().unwrap().get(&key).copied(),
            Some(1),
            "a leader open past SETTLE counts as one proof"
        );
        let (sender, _keep) = h1_sender().await;
        push_idle(&pool, &key, sender, young());
        let mut checkout = Box::pin(pool.reuse_h1(&key, true));
        assert!(
            poll_once(checkout.as_mut()).is_pending(),
            "an unproven origin's just-parked entry must still enter the fresh-gate wait"
        );
        drop(checkout);

        // The second proof flips it: a just-parked entry is handed out at
        // once for a request that may go out again (a GET).
        let (sender, _keep) = h1_sender().await;
        push_idle(&pool, &key, sender, settled());
        assert!(pool.reuse_h1(&key, true).await.is_some());
        assert!(pool.inner.fresh_proven(&key));
        assert!(!pool.inner.fresh_proven(&other), "proof is per origin");
        let (sender, _keep) = h1_sender().await;
        push_idle(&pool, &key, sender, young());
        let mut checkout = Box::pin(pool.reuse_h1(&key, true));
        let handed = match poll_once(checkout.as_mut()) {
            Poll::Ready(conn) => conn,
            Poll::Pending => {
                panic!("a proven origin's just-parked entry must not enter the gate wait")
            }
        };
        let Proto::H1(sender, _) = handed.expect("the live entry is handed out").proto else {
            panic!("an h1 pool must hand out an h1 sender");
        };
        assert!(!sender.is_closed());

        // ...and NOT for one that may not be sent twice: a POST to the same
        // proven origin still pays the full gate.
        let (sender, _keep) = h1_sender().await;
        push_idle(&pool, &key, sender, young());
        let mut checkout = Box::pin(pool.reuse_h1(&key, false));
        assert!(
            poll_once(checkout.as_mut()).is_pending(),
            "a proven origin's POST must still enter the fresh-gate wait"
        );
        drop(checkout);

        // An early close takes the proof back, and a proof earned while the
        // origin is marked does not count.
        pool.inner.saw_an_early_close(&key);
        assert!(!pool.inner.fresh_proven(&key));
        pool.inner.note_reuse_success(&key);
        pool.inner.note_reuse_success(&key);
        assert!(
            !pool.inner.fresh_proven(&key),
            "a marked origin earns no proof"
        );
        assert!(pool.inner.closes_early(&key, Instant::now()));

        // The gate is back: a just-parked entry waits again.
        let (sender, _keep) = h1_sender().await;
        push_idle(&pool, &other, sender, young());
        let mut checkout = Box::pin(pool.reuse_h1(&other, true));
        assert!(
            poll_once(checkout.as_mut()).is_pending(),
            "an unproven origin's just-parked entry must enter the gate wait"
        );
        drop(checkout);
    }

    /// A real dialled plain-TCP connection on an UNPROVEN origin still pays
    /// [`FRESH_GATE`], GET and POST alike: the probe's `Alive` answer (nothing
    /// queued on the socket) cannot see a FIN still in flight, so it never
    /// skips the wait -- an idempotent request whose streaming body cannot be
    /// replayed is lost like a POST if it lands in a close. A fresh parked
    /// entry (re-stamped at the check, so a descheduled host cannot expire the
    /// window first) is arranged for each check.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_plain_tcp_checkout_on_an_unproven_origin_still_pays_the_fresh_gate() {
        use std::task::{Context, Poll, Waker};
        fn poll_once<F: Future + ?Sized>(fut: std::pin::Pin<&mut F>) -> Poll<F::Output> {
            fut.poll(&mut Context::from_waker(Waker::noop()))
        }
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        // A keep-alive origin: answers every request with a 200 and leaves
        // the connection open, so the parked entry's probe reads `Alive`.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    loop {
                        let mut head = Vec::new();
                        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                            let Ok(n) = stream.read(&mut buf).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            head.extend_from_slice(&buf[..n]);
                            if head.len() > 64 * 1024 {
                                return;
                            }
                        }
                        if stream
                            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        let pool = test_pool(Some(Duration::from_secs(90)));
        let dial = || Dial {
            connect_timeout: None,
            alpn: Alpn::default(),
            attempt_timeout: Duration::from_millis(250),
            pin: None,
            dns_order: crate::dns::ResultOrder::Verbatim,
            tls_range: super::super::TlsRange::Both,
        };
        let uri: Uri = format!("http://127.0.0.1:{port}/").parse().unwrap();
        let mut req = Request::new(super::super::transport::empty_body());
        *req.uri_mut() = uri.clone();
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            pool.request(req, false, dial(), None),
        )
        .await
        .expect("the first request timed out")
        .unwrap_or_else(|e| panic!("first request failed: {}", e.error));
        let released = response.extensions().get::<Released>().cloned().unwrap();
        http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap();
        released.settled().await;
        let key = pool_key(&uri, Alpn::default()).unwrap();
        // Stamp the parked entry fresh right before a check: the gate can
        // only be asserted on an entry whose age at the pop armed the wait.
        let restamp = || {
            let mut map = pool.inner.idle.lock().unwrap_or_else(|e| e.into_inner());
            map.get_mut(&key)
                .and_then(|deque| deque.front_mut())
                .expect("the parked entry is in the idle map")
                .parked_at = Instant::now();
        };

        // Unproven origin, just parked, live peer: the probe reads Alive, and
        // an idempotent GET still enters the gate wait rather than going out
        // at once.
        restamp();
        let mut get = Box::pin(pool.reuse_h1(&key, true));
        assert!(
            poll_once(get.as_mut()).is_pending(),
            "a plain-TCP GET on an unproven origin must enter the gate wait, Alive probe or not"
        );
        // Let the gate elapse, then drive the checkout home with the bounded
        // poll loop the other gate tests use (the post-wait `yield_now` yields
        // Pending once under a noop waker).
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut handed = None;
        for _ in 0..8 {
            match poll_once(get.as_mut()) {
                Poll::Ready(conn) => {
                    handed = Some(conn);
                    break;
                }
                Poll::Pending => tokio::task::yield_now().await,
            }
        }
        let conn = handed
            .expect("the GET checkout must complete within 8 polls")
            .expect("the live entry is handed out once the gate has elapsed");
        let (sender, stats) = match conn.proto {
            Proto::H1(sender, stats) => (sender, stats),
            _ => unreachable!("an h1 pop is an h1 Conn"),
        };
        // Re-park the same connection, fresh, and ask for a POST instead:
        // a POST pays the gate too.
        pool.inner
            .idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.clone())
            .or_default()
            .push_back(IdleH1 {
                sender,
                stats,
                info: ConnInfo::default(),
                proxied: false,
                parked_at: Instant::now(),
            });
        let mut post = Box::pin(pool.reuse_h1(&key, false));
        assert!(
            poll_once(post.as_mut()).is_pending(),
            "a POST pays the gate whatever the socket probe says"
        );
    }

    /// An answer-and-close plain-TCP origin: a 200 with a body and NO
    /// `connection: close` header, then the server drops its stream. The
    /// closing entry is never handed out -- `pool.reuse_h1` returns None
    /// (the probe's `Closed` drops it for every checkout, proven origin or
    /// not, any method; or a dispatcher-closed `is_dead` does, or the gate
    /// wait sees the close land) -- and the origin is marked for
    /// [`DISTRUST`]. The server's close is held back until the client's
    /// connection is parked, and the test waits for the server handler to
    /// confirm it dropped its stream, so the FIN is on the way when the
    /// checkout runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_and_close_plain_tcp_entry_is_never_handed_out_and_marks_the_origin() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (close_tx, close_rx) = tokio::sync::oneshot::channel::<()>();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let mut head = Vec::new();
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                head.extend_from_slice(&buf[..n]);
                if head.len() > 64 * 1024 {
                    return;
                }
            }
            // A keep-alive-shaped answer: the body is complete and nothing
            // says close. Only the socket's drop ends the connection, and
            // only when the test allows it (the client is parked by then).
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                .await
                .unwrap();
            let _ = close_rx.await;
            drop(stream);
            // Confirmation that the server side has dropped its stream: the
            // kernel has the close to send by the time this lands.
            let _ = closed_tx.send(());
        });
        let pool = test_pool(Some(Duration::from_secs(90)));
        let dial = Dial {
            connect_timeout: None,
            alpn: Alpn::default(),
            attempt_timeout: Duration::from_millis(250),
            pin: None,
            dns_order: crate::dns::ResultOrder::Verbatim,
            tls_range: super::super::TlsRange::Both,
        };
        let uri: Uri = format!("http://127.0.0.1:{port}/").parse().unwrap();
        let key = pool_key(&uri, Alpn::default()).unwrap();
        let mut req = Request::new(super::super::transport::empty_body());
        *req.uri_mut() = uri.clone();
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            pool.request(req, false, dial, None),
        )
        .await
        .expect("the first request timed out")
        .unwrap_or_else(|e| panic!("first request failed: {}", e.error));
        let released = response.extensions().get::<Released>().cloned().unwrap();
        http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap();
        released.settled().await;
        assert_eq!(idle_count(&pool, &key), 1, "the entry is parked");
        // Let the server close now, and wait until it has dropped its stream.
        close_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), closed_rx)
            .await
            .expect("the server never confirmed dropping its stream")
            .unwrap();
        // The closing entry is never handed out.
        let conn = tokio::time::timeout(Duration::from_secs(10), pool.reuse_h1(&key, true))
            .await
            .expect("the checkout timed out");
        assert!(
            conn.is_none(),
            "the entry whose server closed after answering must not be handed out"
        );
        assert!(
            pool.inner.closes_early(&key, Instant::now()),
            "an answer-and-close entry dropped at checkout marks the origin (#312)"
        );
    }

    /// Deterministic probe-`Closed` immediate drop with NO gate wait. A
    /// current-thread runtime cannot run the connection's dispatcher between
    /// the FIN reaching the kernel and the checkout, so `is_dead()` stays
    /// false while the probe reads `Closed`. Blocking the runtime thread on
    /// the std mpsc recv (after the server thread confirms the drop) keeps
    /// the runtime unpolled until the single poll below, which must be
    /// `Ready(None)` on the FIRST poll: no `Pending` (no gate wait) and no
    /// `Ready(Some)` (handed out). If the probe arm were removed, the first
    /// poll would be `Ready(Some)` (proven + resendable skips the wait) or
    /// `Pending` (proven false, gate armed) -- both fail this test.
    #[tokio::test]
    async fn a_probe_closed_entry_drops_on_the_first_poll_without_a_gate_wait() {
        use std::task::{Context, Poll, Waker};
        fn poll_once<F: Future + ?Sized>(fut: std::pin::Pin<&mut F>) -> Poll<F::Output> {
            fut.poll(&mut Context::from_waker(Waker::noop()))
        }
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (close_tx, close_rx) = std::sync::mpsc::channel::<()>();
        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let mut head = Vec::new();
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    return;
                }
                head.extend_from_slice(&buf[..n]);
                if head.len() > 64 * 1024 {
                    return;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                .unwrap();
            let _ = close_rx.recv();
            drop(stream);
            let _ = dropped_tx.send(());
        });
        let pool = test_pool(Some(Duration::from_secs(90)));
        let dial = Dial {
            connect_timeout: None,
            alpn: Alpn::default(),
            attempt_timeout: Duration::from_millis(250),
            pin: None,
            dns_order: crate::dns::ResultOrder::Verbatim,
            tls_range: super::super::TlsRange::Both,
        };
        let uri: Uri = format!("http://127.0.0.1:{port}/").parse().unwrap();
        let key = pool_key(&uri, Alpn::default()).unwrap();
        let mut req = Request::new(super::super::transport::empty_body());
        *req.uri_mut() = uri.clone();
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            pool.request(req, false, dial, None),
        )
        .await
        .expect("the first request timed out")
        .unwrap_or_else(|e| panic!("first request failed: {}", e.error));
        let released = response.extensions().get::<Released>().cloned().unwrap();
        http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap();
        released.settled().await;
        assert_eq!(idle_count(&pool, &key), 1, "the entry is parked");
        // Prove the origin so only the probe can drop this entry: without
        // the probe arm, a proven origin's GET skips the wait and would be
        // handed out at once.
        pool.inner.note_reuse_success(&key);
        pool.inner.note_reuse_success(&key);
        assert!(pool.inner.fresh_proven(&key), "the origin is proven");
        // Let the server close and BLOCK the runtime thread until it has
        // dropped its stream: the dispatcher is never polled, so the entry
        // stays "alive" to `is_dead()` while the kernel holds the FIN.
        close_tx.send(()).unwrap();
        dropped_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the server never confirmed dropping its stream");
        // The server's drop only QUEUES the FIN: on loopback it can still be
        // on its way when the drop returns (measured on macOS: the probe read
        // `Alive` here and the entry was handed out). Wait for the probe
        // itself to see `Closed` -- a direct non-blocking MSG_PEEK, so this
        // waits without polling the runtime, and the dispatcher still has not
        // run when the poll below happens.
        let probe = || {
            // Clone the stats out of the lock and peek outside it: the map
            // lock is held only for the lookup, not across the syscall.
            let stats = {
                let map = pool.inner.idle.lock().unwrap_or_else(|e| e.into_inner());
                map.get(&key)
                    .and_then(|deque| deque.front())
                    .map(|e| e.stats.clone())
            };
            stats.map(|stats| stats.peer_probe())
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let seen = probe();
            if seen == Some(PeerProbe::Closed) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the FIN never reached the client socket: probe read {seen:?}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut checkout = Box::pin(pool.reuse_h1(&key, true));
        match poll_once(checkout.as_mut()) {
            Poll::Ready(None) => {}
            Poll::Ready(Some(_)) => panic!("a probe-Closed entry was handed out"),
            Poll::Pending => panic!("a probe-Closed entry waited the gate instead of dropping"),
        }
        assert!(
            pool.inner.closes_early(&key, Instant::now()),
            "the probe-Closed drop marks the origin"
        );
        assert!(
            !pool.inner.fresh_proven(&key),
            "the prove-then-close drop takes the proof back"
        );
    }

    /// A probe-`Closed` drop of a connection THIS side closed (`closed_here`
    /// set, the flag JS's socket.destroy() sets) drops the entry without
    /// marking the origin or taking its proof back: our own close says
    /// nothing about how the origin behaves. Same dialled plain-TCP setup as
    /// `a_probe_closed_entry_drops_on_the_first_poll_without_a_gate_wait`.
    #[tokio::test]
    async fn a_probe_closed_entry_closed_here_drops_without_marking_the_origin() {
        use std::task::{Context, Poll, Waker};
        fn poll_once<F: Future + ?Sized>(fut: std::pin::Pin<&mut F>) -> Poll<F::Output> {
            fut.poll(&mut Context::from_waker(Waker::noop()))
        }
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (close_tx, close_rx) = std::sync::mpsc::channel::<()>();
        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let mut head = Vec::new();
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    return;
                }
                head.extend_from_slice(&buf[..n]);
                if head.len() > 64 * 1024 {
                    return;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                .unwrap();
            let _ = close_rx.recv();
            drop(stream);
            let _ = dropped_tx.send(());
        });
        let pool = test_pool(Some(Duration::from_secs(90)));
        let dial = Dial {
            connect_timeout: None,
            alpn: Alpn::default(),
            attempt_timeout: Duration::from_millis(250),
            pin: None,
            dns_order: crate::dns::ResultOrder::Verbatim,
            tls_range: super::super::TlsRange::Both,
        };
        let uri: Uri = format!("http://127.0.0.1:{port}/").parse().unwrap();
        let key = pool_key(&uri, Alpn::default()).unwrap();
        let mut req = Request::new(super::super::transport::empty_body());
        *req.uri_mut() = uri.clone();
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            pool.request(req, false, dial, None),
        )
        .await
        .expect("the first request timed out")
        .unwrap_or_else(|e| panic!("first request failed: {}", e.error));
        let released = response.extensions().get::<Released>().cloned().unwrap();
        http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap();
        released.settled().await;
        assert_eq!(idle_count(&pool, &key), 1, "the entry is parked");
        // Prove the origin and mark the close as this side's, through the
        // parked entry's own shared flag (the connection task's flag).
        pool.inner.note_reuse_success(&key);
        pool.inner.note_reuse_success(&key);
        assert!(pool.inner.fresh_proven(&key), "the origin is proven");
        {
            let map = pool.inner.idle.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&key)
                .and_then(|deque| deque.front())
                .expect("the parked entry")
                .stats
                .closed_here_flag()
                .store(true, Ordering::Release);
        }
        close_tx.send(()).unwrap();
        dropped_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the server never confirmed dropping its stream");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let probe = {
                let stats = {
                    let map = pool.inner.idle.lock().unwrap_or_else(|e| e.into_inner());
                    map.get(&key)
                        .and_then(|deque| deque.front())
                        .map(|e| e.stats.clone())
                };
                stats.map(|s| s.peer_probe())
            };
            if probe == Some(PeerProbe::Closed) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the FIN never reached the client socket: probe read {probe:?}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut checkout = Box::pin(pool.reuse_h1(&key, true));
        match poll_once(checkout.as_mut()) {
            Poll::Ready(None) => {}
            Poll::Ready(Some(_)) => panic!("a probe-Closed entry was handed out"),
            Poll::Pending => panic!("a probe-Closed entry waited the gate instead of dropping"),
        }
        assert!(
            !pool.inner.closes_early(&key, Instant::now()),
            "a close that was ours (closed_here) must not mark the origin"
        );
        assert!(
            pool.inner.fresh_proven(&key),
            "a close that was ours must not take the origin's proof back"
        );
    }

    /// Unread bytes sitting on a parked plain-TCP connection (the probe reads
    /// `Pending`) are neither a close nor proof: the entry is not dropped and
    /// an unproven origin's just-parked entry still enters the fresh gate
    /// (the dispatcher is never polled to resolve the bytes before the poll).
    #[tokio::test]
    async fn a_pending_probe_entry_falls_through_to_the_gate_for_an_unproven_origin() {
        use std::task::{Context, Poll, Waker};
        fn poll_once<F: Future + ?Sized>(fut: std::pin::Pin<&mut F>) -> Poll<F::Output> {
            fut.poll(&mut Context::from_waker(Waker::noop()))
        }
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (garbage_tx, garbage_rx) = std::sync::mpsc::channel::<()>();
        let (wrote_tx, wrote_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let mut head = Vec::new();
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    return;
                }
                head.extend_from_slice(&buf[..n]);
                if head.len() > 64 * 1024 {
                    return;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                .unwrap();
            let _ = garbage_rx.recv();
            // Unread bytes on the now-idle link: the peek answers Pending.
            stream.write_all(b"garbage").unwrap();
            stream.flush().unwrap();
            let _ = wrote_tx.send(());
        });
        let pool = test_pool(Some(Duration::from_secs(90)));
        let dial = Dial {
            connect_timeout: None,
            alpn: Alpn::default(),
            attempt_timeout: Duration::from_millis(250),
            pin: None,
            dns_order: crate::dns::ResultOrder::Verbatim,
            tls_range: super::super::TlsRange::Both,
        };
        let uri: Uri = format!("http://127.0.0.1:{port}/").parse().unwrap();
        let key = pool_key(&uri, Alpn::default()).unwrap();
        let mut req = Request::new(super::super::transport::empty_body());
        *req.uri_mut() = uri.clone();
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            pool.request(req, false, dial, None),
        )
        .await
        .expect("the first request timed out")
        .unwrap_or_else(|e| panic!("first request failed: {}", e.error));
        let released = response.extensions().get::<Released>().cloned().unwrap();
        http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap();
        released.settled().await;
        assert_eq!(idle_count(&pool, &key), 1, "the entry is parked");
        // Block the runtime thread while the server writes: the dispatcher
        // cannot consume the bytes, so the peek keeps answering Pending.
        garbage_tx.send(()).unwrap();
        wrote_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the server never confirmed writing its bytes");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let probe = {
                let stats = {
                    let map = pool.inner.idle.lock().unwrap_or_else(|e| e.into_inner());
                    map.get(&key)
                        .and_then(|deque| deque.front())
                        .map(|e| e.stats.clone())
                };
                stats.map(|s| s.peer_probe())
            };
            if probe == Some(PeerProbe::Pending) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the bytes never reached the client socket: probe read {probe:?}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        // Re-stamp the parked entry fresh so the gate is armed at the pop.
        {
            let mut map = pool.inner.idle.lock().unwrap_or_else(|e| e.into_inner());
            map.get_mut(&key)
                .and_then(|deque| deque.front_mut())
                .expect("the parked entry")
                .parked_at = Instant::now();
        }
        let mut checkout = Box::pin(pool.reuse_h1(&key, true));
        assert!(
            poll_once(checkout.as_mut()).is_pending(),
            "unread bytes on an unproven origin's just-parked entry must still wait the gate"
        );
        drop(checkout);
    }

    /// The post-gate `is_dead()` drop does NOT mark the origin when the close
    /// was ours (`closed_here` set): the same FIN-during-the-gate-wait flow as
    /// `a_fin_landing_during_the_gate_wait_drops_the_entry`, plus the
    /// `closed_here` flag set on the entry's stats.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_local_close_during_the_gate_wait_drops_without_marking_the_origin() {
        use std::task::{Context, Poll, Waker};
        fn poll_once<F: Future + ?Sized>(fut: std::pin::Pin<&mut F>) -> Poll<F::Output> {
            fut.poll(&mut Context::from_waker(Waker::noop()))
        }

        let (sender, server, ended) = h1_sender_watched().await;
        let pool = test_pool(Some(Duration::from_secs(90)));
        let key = pool_key(&"http://gate.test/".parse().unwrap(), Alpn::default()).unwrap();
        let stats = ConnStats::new();
        // The close is OURS: the flag the connection task sets at JS's asking.
        stats
            .closed_here_flag()
            .store(true, std::sync::atomic::Ordering::Release);
        pool.inner
            .idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.clone())
            .or_default()
            .push_back(IdleH1 {
                sender,
                stats,
                info: ConnInfo::default(),
                proxied: false,
                parked_at: Instant::now() + Duration::from_secs(5),
            });
        let mut checkout = Box::pin(pool.reuse_h1(&key, true));
        assert!(
            poll_once(checkout.as_mut()).is_pending(),
            "a just-parked live entry must enter the gate wait, not be handed out"
        );
        drop(server);
        tokio::time::timeout(Duration::from_secs(5), ended)
            .await
            .expect("the connection task never saw its EOF")
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut outcome = "pending";
        for _ in 0..8 {
            match poll_once(checkout.as_mut()) {
                Poll::Ready(None) => {
                    outcome = "dropped";
                    break;
                }
                Poll::Ready(Some(_)) => {
                    outcome = "handed out";
                    break;
                }
                Poll::Pending => tokio::task::yield_now().await,
            }
        }
        assert_eq!(outcome, "dropped", "the closed entry must be dropped");
        assert!(
            !pool.inner.closes_early(&key, Instant::now()),
            "a close that was ours (closed_here) must not mark the origin"
        );
    }

    /// The pop-first invariant of [`Pool::reuse_h1`] (#155): the entry
    /// leaves the idle map when the checkout pops it, BEFORE the gate wait,
    /// so a concurrent checkout under the same key finds nothing rather
    /// than stealing the entry mid-wait. Had the pop come after the sleep,
    /// the second checkout here would take the entry and the first would
    /// wake to age an entry it never got. Polled by hand with a noop waker
    /// so the second checkout runs while the first is pinned inside the
    /// wait, not wherever a scheduler would put it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_checkout_in_the_gate_wait_already_holds_the_entry_it_popped() {
        use std::task::{Context, Poll, Waker};
        fn poll_once<F: Future + ?Sized>(fut: std::pin::Pin<&mut F>) -> Poll<F::Output> {
            fut.poll(&mut Context::from_waker(Waker::noop()))
        }

        let (sender, _keep) = h1_sender().await;
        let pool = test_pool(Some(Duration::from_secs(90)));
        let key = pool_key(&"http://gate.test/".parse().unwrap(), Alpn::default()).unwrap();
        // Stamped ahead of the clock, as in the FIN test above.
        push_idle(&pool, &key, sender, Instant::now() + Duration::from_secs(5));
        let mut first = Box::pin(pool.reuse_h1(&key, true));
        assert!(
            poll_once(first.as_mut()).is_pending(),
            "a just-parked live entry must enter the gate wait, not be handed out"
        );
        // While the first checkout sleeps, the entry is already its own.
        assert!(
            pool.reuse_h1(&key, true).await.is_none(),
            "a concurrent checkout must not steal the entry the first popped"
        );
        assert!(
            !pool
                .inner
                .idle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&key),
            "the idle map must drop the key once its only entry is popped"
        );
        // Let the gate elapse, then drive the first checkout home with the
        // FIN test's bounded poll loop: the post-sleep `yield_now` yields
        // Pending once under a noop waker.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut handed = None;
        for _ in 0..8 {
            match poll_once(first.as_mut()) {
                Poll::Ready(conn) => {
                    handed = Some(conn);
                    break;
                }
                Poll::Pending => tokio::task::yield_now().await,
            }
        }
        let conn = handed
            .expect("the first checkout must complete within 8 polls")
            .expect("the first checkout must hand out the entry it popped");
        let Proto::H1(sender, _) = conn.proto else {
            panic!("an h1 pool must hand out an h1 sender");
        };
        assert!(
            !sender.is_closed(),
            "the handed-out sender is the live entry aged by the wait"
        );
    }

    /// A dead front entry is consumed and skipped, and the live one behind
    /// it is handed out -- the only path by which a checkout gets a SECOND
    /// pooled entry since the pop-first restructure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dead_front_entry_is_dropped_and_the_live_one_behind_is_used() {
        // Waited dead (a bounded poll on its sender), not slept on.
        let dead = dead_h1_sender().await;
        let (live, _keep) = h1_sender().await;
        let pool = test_pool(Some(Duration::from_secs(90)));
        let key = pool_key(&"http://gate.test/".parse().unwrap(), Alpn::default()).unwrap();
        // Parked long enough ago that the front's death says nothing about
        // how the origin closes: one that died just after parking would
        // hold the live one back (#312,
        // `an_origin_that_closed_early_is_not_handed_a_just_parked_connection`).
        let parked_at = Instant::now() - SETTLE - Duration::from_millis(1);
        push_idle(&pool, &key, dead, parked_at);
        push_idle(&pool, &key, live, parked_at);
        let conn = pool
            .reuse_h1(&key, true)
            .await
            .expect("the live entry behind the dead front must be handed out");
        let Proto::H1(handed, _) = conn.proto else {
            panic!("an h1 pool must hand out an h1 sender");
        };
        assert!(
            !handed.is_closed(),
            "the handed-out sender must be the live entry's, not the dead front's"
        );
        assert!(
            pool.reuse_h1(&key, true).await.is_none(),
            "both entries were consumed: the dead front dropped, the live one handed out"
        );
    }

    /// An entry past the idle timeout is dropped at checkout, before the
    /// reaper's next pass ever runs; a fresh one under the same pool is
    /// handed out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_entry_past_the_idle_timeout_is_dropped_at_checkout() {
        const IDLE: Duration = Duration::from_millis(50);
        let (sender, _keep) = h1_sender().await;
        let pool = test_pool(Some(IDLE));
        let key = pool_key(&"http://gate.test/".parse().unwrap(), Alpn::default()).unwrap();
        // Older than the timeout: parked_at is what `idle_left` reads, so no
        // reaper tick is involved in the checkout's own check.
        push_idle(
            &pool,
            &key,
            sender,
            Instant::now() - IDLE - Duration::from_millis(10),
        );
        assert!(
            pool.reuse_h1(&key, true).await.is_none(),
            "an entry past the idle timeout must be dropped, not handed out"
        );
        let (fresh, _keep2) = h1_sender().await;
        push_idle(&pool, &key, fresh, Instant::now());
        assert!(
            pool.reuse_h1(&key, true).await.is_some(),
            "a fresh entry under the same pool must be handed out"
        );
    }

    /// The two per-origin maps do not grow for the life of a long-lived pool:
    /// [`Pool::destroy`] clears the marks and proofs, and a reaper pass
    /// (`clear_expired`) drops a mark that has run out and a proof for an
    /// origin with no parked connection left -- while a proof with a parked
    /// connection behind it stays.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn destroy_clears_marks_and_proofs_and_a_reaper_pass_prunes_a_retained_origin() {
        let pool = test_pool(Some(Duration::from_secs(90)));
        let key = pool_key(&"http://gate.test/".parse().unwrap(), Alpn::default()).unwrap();
        let other = pool_key(&"http://gate.test:8081/".parse().unwrap(), Alpn::default()).unwrap();

        pool.inner.saw_an_early_close(&key);
        pool.inner.note_reuse_success(&other);
        pool.inner.note_reuse_success(&other);
        assert!(pool.inner.closes_early(&key, Instant::now()));
        assert!(pool.inner.fresh_proven(&other));
        pool.destroy();
        assert!(
            pool.inner.closes_early.lock().unwrap().is_empty(),
            "destroy clears the marks"
        );
        assert!(
            pool.inner.fresh_proven.lock().unwrap().is_empty(),
            "destroy clears the proofs"
        );

        // A reaper pass: the mark has run out, the proof has no parked
        // connection behind it -- both go.
        pool.inner
            .closes_early
            .lock()
            .unwrap()
            .insert(key.clone(), Instant::now() - Duration::from_secs(1));
        pool.inner.note_reuse_success(&other);
        pool.inner.note_reuse_success(&other);
        assert!(pool.inner.fresh_proven(&other));
        pool.inner.clear_expired(Duration::from_secs(90));
        assert!(
            !pool.inner.closes_early.lock().unwrap().contains_key(&key),
            "a mark that has run out is pruned"
        );
        assert!(
            !pool.inner.fresh_proven(&other),
            "a proof for an origin with no parked connection is pruned"
        );

        // The same proof with a parked connection behind it survives.
        let (sender, _keep) = h1_sender().await;
        push_idle(&pool, &key, sender, Instant::now());
        pool.inner.note_reuse_success(&key);
        pool.inner.note_reuse_success(&key);
        assert!(pool.inner.fresh_proven(&key));
        pool.inner.clear_expired(Duration::from_secs(90));
        assert!(
            pool.inner.fresh_proven(&key),
            "a proof with a parked connection under its origin stays"
        );
    }
}
