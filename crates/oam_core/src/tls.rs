//! TLS client sockets (node:tls).
//!
//! Client connections use tokio-rustls over a TCP stream, split into
//! independent read/write halves via `tokio::io::split()`. The same
//! remove-await-reinsert discipline as tcp.rs keeps locks short.
//!
//! Certificate verification is rustls's webpki verifier wrapped in
//! `NodeCertVerifier`, which adds the two things Node's OpenSSL-backed
//! client does that webpki does not: it accepts a peer certificate the user
//! trusts BY NAME (the `ca` option, or the NODE_EXTRA_CA_CERTS bundle) as
//! the server's own certificate, and it reports a refusal in Node's terms
//! (`DEPTH_ZERO_SELF_SIGNED_CERT`, `CERT_HAS_EXPIRED`,
//! `ERR_TLS_CERT_ALTNAME_INVALID`, ...) rather than rustls's. The codes,
//! messages and precedence rules were measured on node v22.22.2; the host
//! name check (`check_identity`, `domain_to_ascii`) and the verdict's
//! re-check of a name webpki accepted follow node v22.23.5, whose
//! checkServerIdentity changed (CVE-2026-48618, CVE-2026-106069).
//!
//! Server-side TLS for node:tls servers -- and http2.createSecureServer,
//! which is one -- is server.rs (the secure context, the per-connection
//! handshake, Node's client-certificate verdicts) and keys.rs (encrypted
//! keys, PKCS#12). node:https's server (`https_serve` in http_server.rs)
//! runs the same per-connection handshake, then serves the connection with
//! hyper exactly as a plain HTTP one (shared HttpState, same ops).

use crate::{OpOutcome, node_errno, node_error_code, node_error_message};
use rustls::CertificateError;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::pem::{Error as PemError, PemObject};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::BufReader;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use x509_parser::certificate::X509Certificate;
use x509_parser::parse_x509_certificate;
use x509_parser::time::ASN1Time;

mod chain;
mod flight;
mod keys;
pub mod mlkem_kx;
pub mod names;
pub mod roots;
pub mod server;

type ClientStream = tokio_rustls::client::TlsStream<flight::HeldFlight<tokio::net::TcpStream>>;
type ServerStream = tokio_rustls::server::TlsStream<server::ServerIo>;
/// A client over a pipe JS pumps to a socket it already has
/// (`tls.connect({ socket })`, crate::byte_pipe).
type WrappedStream = tokio_rustls::client::TlsStream<flight::HeldFlight<tokio::io::DuplexStream>>;

enum TlsReader {
    Client(ReadHalf<ClientStream>),
    Server(ReadHalf<ServerStream>),
    Wrapped(ReadHalf<WrappedStream>),
}

enum TlsWriter {
    Client(WriteHalf<ClientStream>),
    Server(WriteHalf<ServerStream>),
    Wrapped(WriteHalf<WrappedStream>),
}

#[derive(Default)]
pub struct TlsState {
    readers: HashMap<u64, TlsReader>,
    writers: HashMap<u64, TlsWriter>,
    /// Handles closed while a read or write had a half checked out. The
    /// marker keeps that half from being reinserted when its await returns,
    /// and the LAST checked-out half to come back removes it -- so the set
    /// only ever holds handles with work outstanding. It used to keep every
    /// closed handle's id for the life of the process (#139).
    closed: HashSet<u64>,
    /// Halves currently out of the maps for an await, per handle. Bumped by
    /// `take_reader` / `take_writer`, released by `InFlight`'s drop.
    in_flight: HashMap<u64, u32>,
    /// Per-handle cancellation, mirroring tcp.rs's accept cancel. A parked
    /// `tls_read` holds a `ReadHalf` from `tokio::io::split` (a BiLock: the
    /// socket only closes once BOTH halves drop). Without this, `tls_close`
    /// cannot tear down a connection whose read is parked waiting for bytes
    /// that never come -- the read stays in-flight, the event loop never
    /// drains, and the process hangs at exit. `tls_close` fires the Notify so
    /// the parked read drops its half and the socket closes.
    cancel: HashMap<u64, Arc<tokio::sync::Notify>>,
    /// The same for the write half: a `tls_write` the peer is not draining,
    /// or a `tls_shutdown` behind one, parks for as long as the peer likes
    /// while holding the other half of the BiLock. `tls_close` fires this so
    /// the parked op drops its half, as tcp.rs's write does on its close
    /// wake. One writer op is out per handle at a time (the half is taken
    /// from `writers`), so one Notify and `notify_one` serve it.
    write_cancel: HashMap<u64, Arc<tokio::sync::Notify>>,
    /// Server secure contexts by id (server.rs), one per `tls.createServer`.
    contexts: HashMap<u64, Arc<server::ServerContext>>,
    /// Client secure contexts by id (`ClientContext`), one per
    /// `tls.createSecureContext` that carries a key, a certificate or a pfx.
    client_contexts: HashMap<u64, Arc<ClientContext>>,
    /// A client connection's held final handshake flight (flight.rs), until
    /// the first read, write or shutdown on it lets it go.
    flight_gates: HashMap<u64, Arc<flight::FlightGate>>,
}

impl TlsState {
    fn take_reader(&mut self, handle: u64) -> Option<TlsReader> {
        let reader = self.readers.remove(&handle)?;
        *self.in_flight.entry(handle).or_insert(0) += 1;
        Some(reader)
    }

    /// The connection is in use: its held final flight goes out ahead of
    /// what is asked of it (flight.rs).
    fn release_flight(&mut self, handle: u64) {
        if let Some(gate) = self.flight_gates.remove(&handle) {
            gate.release();
        }
    }

    fn take_writer(&mut self, handle: u64) -> Option<TlsWriter> {
        let writer = self.writers.remove(&handle)?;
        *self.in_flight.entry(handle).or_insert(0) += 1;
        Some(writer)
    }

    /// [`Self::take_writer`] with the handle's write-cancel Notify, minted
    /// only when there is a half to park on (one made for a closed handle
    /// would outlive it; #139).
    fn take_writer_cancellable(
        &mut self,
        handle: u64,
    ) -> Option<(TlsWriter, Arc<tokio::sync::Notify>)> {
        let writer = self.take_writer(handle)?;
        let notify = self
            .write_cancel
            .entry(handle)
            .or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
            .clone();
        Some((writer, notify))
    }

    /// One checked-out half is back (reinserted or dropped). The last one
    /// back after a `tls_close` clears the closed marker, so nothing about
    /// the handle outlives its final await.
    fn release(&mut self, handle: u64) {
        if let Some(n) = self.in_flight.get_mut(&handle) {
            *n -= 1;
            if *n == 0 {
                self.in_flight.remove(&handle);
                self.closed.remove(&handle);
            }
        }
    }

    /// (closed markers, cancel notifies, handles with a half in flight,
    /// readers, writers): all five are 0 once every handle is closed.
    #[cfg(test)]
    pub(crate) fn bookkeeping(&self) -> (usize, usize, usize, usize, usize) {
        (
            self.closed.len(),
            self.cancel.len() + self.write_cancel.len(),
            self.in_flight.len(),
            self.readers.len(),
            self.writers.len(),
        )
    }
}

pub type TlsRegistry = Arc<Mutex<TlsState>>;

/// A half checked out of the registry for an await. Dropping it releases
/// the handle's in-flight count on every exit path -- reinserted, dropped
/// after an error, or dropped because `tls_close` fired the cancel -- so the
/// closed marker cannot outlive the await that needed it.
struct InFlight {
    registry: TlsRegistry,
    handle: u64,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .release(self.handle);
    }
}

fn reinsert_reader(registry: &TlsRegistry, handle: u64, reader: TlsReader) -> bool {
    let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
    if guard.closed.contains(&handle) {
        drop(reader);
        false
    } else {
        guard.readers.insert(handle, reader);
        true
    }
}

fn reinsert_writer(registry: &TlsRegistry, handle: u64, writer: TlsWriter) -> bool {
    let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
    if guard.closed.contains(&handle) {
        drop(writer);
        false
    } else {
        guard.writers.insert(handle, writer);
        true
    }
}

/// Node's error `code` for a fatal alert the peer sent: `ERR_SSL_` and
/// OpenSSL's reason string for the alert, uppercased with underscores --
/// the SSL3-era alerts spelled `SSL/TLS` (OpenSSL 3's spelling; 1.1 said
/// `SSLV3`), the rest `TLSV1` or `TLSV13`, and five of them without the
/// word `ALERT`. Measured on Node v22.22.2 (OpenSSL 3.5.5) for every
/// description a raw server can send, on both sides of a connection: a
/// client names the alert its server sent, a server (`tlsClientError`) the
/// one its client sent. `None` for a description OpenSSL has no name for,
/// and for `close_notify` sent as fatal (rustls reports it as the alert it
/// is when it arrives mid-handshake): a bare `tls.connect` socket reports
/// the transport closing (`disconnected_before_secure`), one with a write
/// queued behind the handshake that write's `EPROTO` (`alert_outcome`), as
/// Node does for both.
pub(crate) fn alert_code(alert: rustls::AlertDescription) -> Option<&'static str> {
    use rustls::AlertDescription as A;
    Some(match alert {
        A::UnexpectedMessage => "ERR_SSL_SSL/TLS_ALERT_UNEXPECTED_MESSAGE",
        A::BadRecordMac => "ERR_SSL_SSL/TLS_ALERT_BAD_RECORD_MAC",
        A::DecryptionFailed => "ERR_SSL_TLSV1_ALERT_DECRYPTION_FAILED",
        A::RecordOverflow => "ERR_SSL_TLSV1_ALERT_RECORD_OVERFLOW",
        A::DecompressionFailure => "ERR_SSL_SSL/TLS_ALERT_DECOMPRESSION_FAILURE",
        A::HandshakeFailure => "ERR_SSL_SSL/TLS_ALERT_HANDSHAKE_FAILURE",
        A::NoCertificate => "ERR_SSL_SSL/TLS_ALERT_NO_CERTIFICATE",
        A::BadCertificate => "ERR_SSL_SSL/TLS_ALERT_BAD_CERTIFICATE",
        A::UnsupportedCertificate => "ERR_SSL_SSL/TLS_ALERT_UNSUPPORTED_CERTIFICATE",
        A::CertificateRevoked => "ERR_SSL_SSL/TLS_ALERT_CERTIFICATE_REVOKED",
        A::CertificateExpired => "ERR_SSL_SSL/TLS_ALERT_CERTIFICATE_EXPIRED",
        A::CertificateUnknown => "ERR_SSL_SSL/TLS_ALERT_CERTIFICATE_UNKNOWN",
        A::IllegalParameter => "ERR_SSL_SSL/TLS_ALERT_ILLEGAL_PARAMETER",
        A::UnknownCA => "ERR_SSL_TLSV1_ALERT_UNKNOWN_CA",
        A::AccessDenied => "ERR_SSL_TLSV1_ALERT_ACCESS_DENIED",
        A::DecodeError => "ERR_SSL_TLSV1_ALERT_DECODE_ERROR",
        A::DecryptError => "ERR_SSL_TLSV1_ALERT_DECRYPT_ERROR",
        A::ExportRestriction => "ERR_SSL_TLSV1_ALERT_EXPORT_RESTRICTION",
        A::ProtocolVersion => "ERR_SSL_TLSV1_ALERT_PROTOCOL_VERSION",
        A::InsufficientSecurity => "ERR_SSL_TLSV1_ALERT_INSUFFICIENT_SECURITY",
        A::InternalError => "ERR_SSL_TLSV1_ALERT_INTERNAL_ERROR",
        A::InappropriateFallback => "ERR_SSL_TLSV1_ALERT_INAPPROPRIATE_FALLBACK",
        A::UserCanceled => "ERR_SSL_TLSV1_ALERT_USER_CANCELLED",
        A::NoRenegotiation => "ERR_SSL_TLSV1_ALERT_NO_RENEGOTIATION",
        A::MissingExtension => "ERR_SSL_TLSV13_ALERT_MISSING_EXTENSION",
        A::UnsupportedExtension => "ERR_SSL_TLSV1_UNSUPPORTED_EXTENSION",
        A::CertificateUnobtainable => "ERR_SSL_TLSV1_CERTIFICATE_UNOBTAINABLE",
        A::UnrecognisedName => "ERR_SSL_TLSV1_UNRECOGNIZED_NAME",
        A::BadCertificateStatusResponse => "ERR_SSL_TLSV1_BAD_CERTIFICATE_STATUS_RESPONSE",
        A::BadCertificateHashValue => "ERR_SSL_TLSV1_BAD_CERTIFICATE_HASH_VALUE",
        A::UnknownPSKIdentity => "ERR_SSL_TLSV1_ALERT_UNKNOWN_PSK_IDENTITY",
        A::CertificateRequired => "ERR_SSL_TLSV13_ALERT_CERTIFICATE_REQUIRED",
        A::NoApplicationProtocol => "ERR_SSL_TLSV1_ALERT_NO_APPLICATION_PROTOCOL",
        _ => return None,
    })
}

/// The fatal alert an io error from rustls carries, if it carries one.
/// tokio-rustls wraps the `rustls::Error` as the inner error of an
/// `InvalidData` io error (not its `source()`), so it is opened here.
pub(crate) fn received_alert(error: &std::io::Error) -> Option<rustls::AlertDescription> {
    match error.get_ref()?.downcast_ref::<rustls::Error>()? {
        rustls::Error::AlertReceived(alert) => Some(*alert),
        _ => None,
    }
}

/// Node's error for a fatal alert the server sent: its code, with rustls's
/// text for the message (Node's is an OpenSSL diagnostic carrying its build
/// path; docs/node-divergences.md entry 34). An alert Node has no name for
/// is `EPROTO` with no syscall -- the protocol failed, in no named way --
/// which the JS side shapes as Node does (measured on v22.22.2 with a raw
/// server sending description 255): the disconnect below on a bare socket,
/// the failed write's `write EPROTO` once a write was queued behind the
/// handshake, as for every named alert.
fn alert_outcome(alert: rustls::AlertDescription) -> OpOutcome {
    let message = format!("received fatal alert: {alert:?}");
    match alert_code(alert) {
        Some(code) => OpOutcome::node_failed(code, message),
        None => OpOutcome::node_failed("EPROTO", message),
    }
}

/// Node's error when the transport closes before the handshake is done --
/// the server went away, or sent an alert OpenSSL could not name to a
/// socket with nothing queued -- an `ECONNRESET` with Node's own message
/// and no syscall (`path`, `host`, `port` and `localAddress` are added by
/// the JS side, which has the options).
pub(crate) fn disconnected_before_secure() -> OpOutcome {
    OpOutcome::node_failed(
        "ECONNRESET",
        "Client network socket disconnected before secure TLS connection was established"
            .to_string(),
    )
}

/// The TLS `protocol_version` fatal alert as one record on the wire: content
/// type alert (21), record-layer version TLS 1.2, length 2, level fatal (2),
/// description protocol_version (70).
const PROTOCOL_VERSION_ALERT: [u8; 7] = [0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x46];

/// Refuse an accepted connection on a server that has no protocol version to
/// offer (`maxVersion` below TLS 1.2, or `minVersion` above `maxVersion`), the
/// way OpenSSL's server does: answer the ClientHello with a fatal
/// `protocol_version` alert and close. The client -- rustls or OpenSSL alike
/// -- then reports `ERR_SSL_TLSV1_ALERT_PROTOCOL_VERSION`, as it does against
/// Node, instead of waiting on a ServerHello that never comes (measured: an
/// unanswered accept hung the client until its own timeout). The hello is
/// read first so the close sends FIN rather than RST -- unread inbound bytes
/// at close reset the connection on every platform, and a reset can discard
/// the alert before the client reads it -- and the socket is then drained to
/// the client's close so the alert is delivered before it goes. Every wait
/// is bounded -- the reads for a client that sends nothing or never closes,
/// and the write and shutdown for a pipe whose peer never reads.
pub(crate) async fn refuse_no_protocols(mut stream: crate::tcp::PlainStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let bound = std::time::Duration::from_secs(5);
    let mut hello = [0u8; 4096];
    let _ = tokio::time::timeout(bound, stream.read(&mut hello)).await;
    let _ = tokio::time::timeout(bound, stream.write_all(&PROTOCOL_VERSION_ALERT)).await;
    let _ = tokio::time::timeout(bound, stream.shutdown()).await;
    let _ = tokio::time::timeout(bound, async {
        let mut sink = [0u8; 1024];
        while matches!(stream.read(&mut sink).await, Ok(n) if n > 0) {}
    })
    .await;
}

fn tls_fail(error: std::io::Error, syscall: &str, target: &str) -> OpOutcome {
    // A fatal alert the server sent after the handshake -- a TLS 1.3 server
    // requiring a client certificate sends `certificate_required` then --
    // arrives on a read or a write, and is named as Node names it (#196).
    if let Some(alert) = received_alert(&error) {
        return alert_outcome(alert);
    }
    let code = node_error_code(&error);
    // syscall + errno, but no `path`: a host:port is not a filesystem path,
    // and node does not put one on a net error.
    OpOutcome::node_failed_io(
        code,
        node_error_message(code, syscall, target, &error),
        syscall,
        None,
        &error,
    )
}

// ----------------------------------------------------------- NODE_EXTRA_CA_CERTS

/// What `NODE_EXTRA_CA_CERTS` named, read once per process.
#[derive(Debug, Default)]
pub struct ExtraCaCerts {
    pub certs: Vec<CertificateDer<'static>>,
    /// Node's one-line warning for a file that could not be loaded (missing,
    /// unreadable, or a PEM section that would not decode), verbatim.
    pub warning: Option<String>,
}

static EXTRA_CA_CERTS: OnceLock<ExtraCaCerts> = OnceLock::new();

/// The `NODE_EXTRA_CA_CERTS` bundle, loaded on first call and cached for the
/// process. Node reads the variable in its crypto initialisation -- before
/// any script runs, whether or not a TLS connection ever follows -- and
/// prints the load warning right there, as a bare `Warning: ...` line on
/// stderr: not through `process.emitWarning`, so `--no-warnings` does not
/// silence it and `process.on('warning')` never sees it (measured on
/// v22.22.2). The engine calls this once at isolate creation (`JsRuntime`)
/// and `CoreRuntime::new` calls it too, so oam does the same at boot even
/// when the CoreRuntime itself is only built lazily on first use.
pub fn extra_ca_certs() -> &'static ExtraCaCerts {
    EXTRA_CA_CERTS.get_or_init(|| {
        let loaded = match std::env::var_os("NODE_EXTRA_CA_CERTS") {
            Some(path) if !path.is_empty() => load_extra_ca_file(&path),
            _ => ExtraCaCerts::default(),
        };
        if let Some(warning) = &loaded.warning {
            eprintln!("{warning}");
        }
        loaded
    })
}

/// The process default trust store once `tls.setDefaultCACertificates`
/// replaces it (Node 22.15+). `None` until then: the bundled roots plus
/// `NODE_EXTRA_CA_CERTS`, as `build_client_config` composes them. `Some` --
/// even `Some(empty)`, which trusts nothing -- once set, and used for a
/// connection with no `ca` of its own and read back by
/// `tls.getCACertificates('default')`. Process-global runtime state, so a
/// fresh `None` at every start. #199.
static DEFAULT_CA_OVERRIDE: Mutex<Option<Vec<CertificateDer<'static>>>> = Mutex::new(None);

/// Replace the process default trust store with `pems` (each parsed as PEM,
/// duplicates dropped). `Some` is the count kept; an empty array is accepted
/// and trusts nothing. `None` -- the store left as it was -- when the array
/// has entries but none parse, which the caller throws as Node's
/// `ERR_CRYPTO_OPERATION_FAILED`. #199.
pub fn set_default_ca_certificates(pems: &[String]) -> Option<usize> {
    let mut certs: Vec<CertificateDer<'static>> = Vec::new();
    for pem in pems {
        for der in rustls_pemfile::certs(&mut BufReader::new(pem.as_bytes())).flatten() {
            if !certs.iter().any(|kept| kept.as_ref() == der.as_ref()) {
                certs.push(der);
            }
        }
    }
    if !pems.is_empty() && certs.is_empty() {
        return None;
    }
    let count = certs.len();
    *DEFAULT_CA_OVERRIDE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(certs);
    Some(count)
}

/// The process default trust store override, if one is set. #199.
fn default_ca_override() -> Option<Vec<CertificateDer<'static>>> {
    DEFAULT_CA_OVERRIDE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// `tls.getCACertificates('default')`'s list once the store is replaced: the
/// override's certificates as PEM (each with a trailing newline, as Node
/// re-emits them), or `None` when no override is set (the JS layer then
/// composes bundled + extra). #199.
pub fn default_ca_override_pems() -> Option<Vec<String>> {
    default_ca_override().map(|certs| {
        certs
            .iter()
            .map(|cert| roots::pem_string(cert.as_ref()))
            .collect()
    })
}

/// Read one extra-CA bundle the way Node's `AddCertsFromFile` does: every
/// certificate up to the first section that will not decode is kept, and
/// that section (or a file that could not be opened) becomes the warning.
/// A file with no certificate in it is silently empty -- OpenSSL's
/// `PEM_R_NO_START_LINE` is its end-of-file, not an error.
pub fn load_extra_ca_file(path: &OsStr) -> ExtraCaCerts {
    let display = path.to_string_lossy();
    let warn = |err: String| {
        Some(format!(
            "Warning: Ignoring extra certs from `{display}`, load failed: {err}"
        ))
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => {
            // A directory: OpenSSL's fopen fails with ERROR_ACCESS_DENIED
            // on Windows, which Node then prints as errno 5 (`error:80000005:
            // system library::Input/output error`, measured), and its fread
            // fails with EISDIR elsewhere. std reports the open differently,
            // so the number comes from here.
            let e = if std::path::Path::new(path).is_dir() {
                std::io::Error::from_raw_os_error(if cfg!(windows) { 5 } else { 21 })
            } else {
                e
            };
            return ExtraCaCerts {
                certs: Vec::new(),
                warning: warn(openssl_system_error(&e)),
            };
        }
    };
    let (certs, error) = pem_certs_until_error(&bytes);
    ExtraCaCerts {
        certs,
        warning: error.and_then(warn),
    }
}

/// Certificates in PEM order up to the first section OpenSSL would refuse,
/// with that refusal in OpenSSL's `error:<code>:PEM routines::<reason>`
/// spelling (the codes are `ERR_LIB_PEM` | `PEM_R_*`).
fn pem_certs_until_error(bytes: &[u8]) -> (Vec<CertificateDer<'static>>, Option<String>) {
    let mut certs = Vec::new();
    for item in CertificateDer::pem_slice_iter(bytes) {
        match item {
            Ok(cert) => certs.push(cert),
            Err(PemError::Base64Decode(_)) => {
                return (
                    certs,
                    Some("error:04800064:PEM routines::bad base64 decode".to_string()),
                );
            }
            Err(PemError::MissingSectionEnd { .. }) => {
                return (
                    certs,
                    Some("error:04800066:PEM routines::bad end line".to_string()),
                );
            }
            // A malformed BEGIN line, or nothing further: OpenSSL scans to
            // the end of the file and stops without complaint.
            Err(_) => break,
        }
    }
    (certs, None)
}

/// OpenSSL's rendering of a system-library error: `error:8000XXXX:system
/// library::<strerror>`, where XXXX is the OS error in hex. Node reports
/// `GetLastError()` on Windows and `errno` elsewhere -- `raw_os_error()` is
/// exactly that value -- and renders it with the C runtime's `strerror`,
/// even on Windows, where the number is not an errno at all (a directory is
/// `error:80000005:system library::Input/output error`: ERROR_ACCESS_DENIED
/// printed as EIO). Measured for ENOENT on v22.22.2.
fn openssl_system_error(error: &std::io::Error) -> String {
    match error.raw_os_error() {
        Some(code) => format!(
            "error:{:08X}:system library::{}",
            0x8000_0000u32 | code as u32,
            crt_strerror(code)
        ),
        None => format!("error:80000000:system library::{error}"),
    }
}

/// The C runtime's `strerror` text for an error number.
fn crt_strerror(code: i32) -> String {
    #[cfg(windows)]
    {
        // The UCRT table (verbatim: `strerror(n)` for n in 0..=42). std's
        // description on Windows is the Win32 message, not this one.
        const TABLE: [&str; 43] = [
            "No error",
            "Operation not permitted",
            "No such file or directory",
            "No such process",
            "Interrupted function call",
            "Input/output error",
            "No such device or address",
            "Arg list too long",
            "Exec format error",
            "Bad file descriptor",
            "No child processes",
            "Resource temporarily unavailable",
            "Not enough space",
            "Permission denied",
            "Bad address",
            "Unknown error",
            "Resource device",
            "File exists",
            "Improper link",
            "No such device",
            "Not a directory",
            "Is a directory",
            "Invalid argument",
            "Too many open files in system",
            "Too many open files",
            "Inappropriate I/O control operation",
            "Unknown error",
            "File too large",
            "No space left on device",
            "Invalid seek",
            "Read-only file system",
            "Too many links",
            "Broken pipe",
            "Domain error",
            "Result too large",
            "Unknown error",
            "Resource deadlock avoided",
            "Unknown error",
            "Filename too long",
            "No locks available",
            "Function not implemented",
            "Directory not empty",
            "Illegal byte sequence",
        ];
        usize::try_from(code)
            .ok()
            .and_then(|i| TABLE.get(i))
            .unwrap_or(&"Unknown error")
            .to_string()
    }
    #[cfg(not(windows))]
    {
        // std renders a raw OS error as "<strerror> (os error N)".
        let text = std::io::Error::from_raw_os_error(code).to_string();
        match text.rfind(" (os error ") {
            Some(at) => text[..at].to_string(),
            None => text,
        }
    }
}

// ------------------------------------------------------ certificate verdicts

/// A refused certificate, in Node's terms: `code` is what `err.code` and
/// `socket.authorizationError` carry; `message` is `err.message`. `code` is
/// None for a rustls refusal Node has no name for -- the caller then falls
/// back to the raw I/O error, as before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyFailure {
    pub code: Option<&'static str>,
    pub message: String,
}

/// The hint Node appends to the reason of the verify errors a missing trust
/// anchor causes, when it runs without `--use-system-ca` (oam has no such
/// flag, so always). Measured on v26.13.1: `DEPTH_ZERO_SELF_SIGNED_CERT`,
/// `UNABLE_TO_VERIFY_LEAF_SIGNATURE` and `UNABLE_TO_GET_ISSUER_CERT` carry
/// it; `SELF_SIGNED_CERT_IN_CHAIN`, `UNABLE_TO_GET_ISSUER_CERT_LOCALLY` and
/// the date and name refusals do not.
pub const SYSTEM_CA_HINT: &str =
    "; if the root CA is installed locally, try running Node.js with --use-system-ca";

impl VerifyFailure {
    fn named(code: &'static str, message: &str) -> Self {
        let hinted = matches!(
            code,
            "DEPTH_ZERO_SELF_SIGNED_CERT"
                | "UNABLE_TO_VERIFY_LEAF_SIGNATURE"
                | "UNABLE_TO_GET_ISSUER_CERT"
        );
        Self {
            code: Some(code),
            message: if hinted {
                format!("{message}{SYSTEM_CA_HINT}")
            } else {
                message.to_string()
            },
        }
    }
}

/// A refusal in Node's terms carried out of a verifier that is not
/// [`NodeCertVerifier`] -- the fetch transport's platform verifier -- as
/// `CertificateError::Other`, so the transport can report Node's code
/// (`http_client::transport`).
#[derive(Debug)]
pub struct NodeCertRefusal(pub VerifyFailure);

impl std::fmt::Display for NodeCertRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl std::error::Error for NodeCertRefusal {}

/// Node's name for a certificate another verifier refused with `error`: the
/// validity period first (OpenSSL's precedence, as in
/// [`NodeCertVerifier::verdict`]), then the refusal itself -- a name mismatch
/// by Node's `checkServerIdentity`, anything else by the chain the peer
/// presented, which is what OpenSSL reports and the one reading that every
/// platform's verifier agrees on. None when the refusal is not about the
/// certificate at all, or when Node's own name check would have accepted the
/// name; the caller then keeps the error it had.
pub(crate) fn refusal_in_node_terms(
    end_entity: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
    server_name: &ServerName<'_>,
    now: UnixTime,
    error: &rustls::Error,
) -> Option<VerifyFailure> {
    if let Some((failure, _)) = validity_refusal(end_entity, now) {
        return Some(failure);
    }
    let rustls::Error::InvalidCertificate(reason) = error else {
        return None;
    };
    match reason {
        CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
            check_server_identity(server_name, end_entity.as_ref()).err()
        }
        // Everything else is the platform saying it could not build a chain
        // it trusts, and each platform says it differently: webpki answers
        // `UnknownIssuer`, while Apple's Security framework names only
        // `errSecCreateChainFailed` that way and returns every other verdict
        // as an opaque `Other(<OSStatus>)` (rustls-platform-verifier's
        // `apple.rs`). Reading the reason is therefore not portable --
        // matching on `UnknownIssuer` alone left a refused certificate
        // unnamed on macOS, so the transport reported it as `ECONNRESET`
        // `socket hang up`, which is the very thing having a name is for.
        // node does not read a reason either: OpenSSL's verdict comes off
        // the chain that was presented, so take it off the chain here too,
        // for any refusal the arms above have not already named.
        reason => named_refusal(reason)
            .or_else(|| Some(classify_unknown_issuer(end_entity, intermediates, &[]))),
    }
}

/// A leaf outside its validity period: `CERT_HAS_EXPIRED` /
/// `CERT_NOT_YET_VALID`, whatever else is wrong with it.
fn validity_refusal(
    end_entity: &CertificateDer<'_>,
    now: UnixTime,
) -> Option<(VerifyFailure, rustls::Error)> {
    let (_, leaf) = parse_x509_certificate(end_entity.as_ref()).ok()?;
    let at = ASN1Time::from_timestamp(now.as_secs() as i64).ok()?;
    let validity = leaf.validity();
    if at.timestamp() > validity.not_after.timestamp() {
        return Some((
            VerifyFailure::named("CERT_HAS_EXPIRED", "certificate has expired"),
            CertificateError::Expired.into(),
        ));
    }
    if at.timestamp() < validity.not_before.timestamp() {
        return Some((
            VerifyFailure::named("CERT_NOT_YET_VALID", "certificate is not yet valid"),
            CertificateError::NotValidYet.into(),
        ));
    }
    None
}

/// The refusals whose Node name follows from rustls's reason alone.
fn named_refusal(reason: &CertificateError) -> Option<VerifyFailure> {
    Some(match reason {
        CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
            VerifyFailure::named("CERT_HAS_EXPIRED", "certificate has expired")
        }
        CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
            VerifyFailure::named("CERT_NOT_YET_VALID", "certificate is not yet valid")
        }
        CertificateError::Revoked => VerifyFailure::named("CERT_REVOKED", "certificate revoked"),
        CertificateError::BadSignature => {
            VerifyFailure::named("CERT_SIGNATURE_FAILURE", "certificate signature failure")
        }
        // OpenSSL 3's text (1.1 said "unsupported"; measured on v22.22.2).
        CertificateError::InvalidPurpose | CertificateError::InvalidPurposeContext { .. } => {
            VerifyFailure::named("INVALID_PURPOSE", "unsuitable certificate purpose")
        }
        CertificateError::UnhandledCriticalExtension => VerifyFailure::named(
            "UNHANDLED_CRITICAL_EXTENSION",
            "unhandled critical extension",
        ),
        _ => return None,
    })
}

/// Where the verifier leaves its verdict for `tls_connect_pinned` to read after
/// the handshake: None means the certificate was accepted.
type VerifySlot = Arc<Mutex<Option<(VerifyFailure, Vec<Vec<u8>>)>>>;

/// rustls's webpki verification plus Node's departures from it.
#[derive(Debug)]
struct NodeCertVerifier {
    /// Chain verification against the trust anchors; None when there is no
    /// anchor at all (a `ca` made only of non-self-signed certificates),
    /// where every chain is an unknown issuer and only a trusted leaf can
    /// pass.
    inner: Option<Arc<rustls::client::WebPkiServerVerifier>>,
    /// The handshake signature algorithms (ring's), used directly so the
    /// server proves it holds the certificate's key with or without
    /// `inner`, in advisory mode too.
    supported: rustls::crypto::WebPkiSupportedAlgorithms,
    /// Certificates the user trusts by name: the `ca` option, or the
    /// NODE_EXTRA_CA_CERTS bundle when there is no `ca` (never a bundled
    /// Mozilla root). A peer certificate byte-equal to one of these is the
    /// server's own certificate and is accepted after the validity, purpose
    /// and hostname checks -- OpenSSL's last-resort rule for a leaf that is
    /// itself in the store, which is how Node connects to a self-signed dev
    /// certificate passed as `ca`. rustls alone refuses a CA:TRUE one as
    /// `CaUsedAsEndEntity`.
    trusted_leaves: Vec<CertificateDer<'static>>,
    /// The user's certificates that are NOT self-signed. OpenSSL uses a
    /// store certificate to build the chain but, without
    /// X509_V_FLAG_PARTIAL_CHAIN (Node never sets it), only a self-signed
    /// one anchors it: `ca: <intermediate>` on its own fails with
    /// `UNABLE_TO_GET_ISSUER_CERT` (measured), while `ca: [intermediate,
    /// root]` verifies a server that sends its leaf alone. So these are
    /// offered to webpki as intermediates, never as anchors.
    trusted_non_anchors: Vec<CertificateDer<'static>>,
    /// Known but not trusted: the NODE_EXTRA_CA_CERTS bundle when a `ca`
    /// option replaces it. Node still completes the peer's chain through
    /// them before refusing it, and the refusal names the chain it built
    /// (`SELF_SIGNED_CERT_IN_CHAIN`, not `UNABLE_TO_VERIFY_LEAF_SIGNATURE`),
    /// so they inform the error code and nothing else.
    untrusted_known: Vec<CertificateDer<'static>>,
    /// The user's self-signed certificates OpenSSL does not take as a CA
    /// for a server chain (`anchor_refusal`): no anchors here either, and a
    /// chain that ends at one is refused under the name kept with it.
    refused_anchors: Vec<RefusedAnchor>,
    /// rejectUnauthorized:false -- verify and record, never fail the
    /// handshake. What fills `socket.authorized` / `authorizationError`.
    advisory: bool,
    /// Whether the host name is checked here. Node checks it with
    /// `options.checkServerIdentity` once the chain is trusted; when that is
    /// tls.checkServerIdentity itself the check runs here (the same
    /// algorithm, on the DER), and when it is the caller's own function the
    /// JS layer calls it and the chain is all that is judged here.
    check_name: bool,
    /// The host name node checks, when rustls could not carry it as the
    /// `ServerName` (`client_handshake`: a `servername` that is not a DNS
    /// name to rustls, such as `127.1` or a fullwidth name): the handshake
    /// then runs on a placeholder name and this is what `check_identity`
    /// judges. None: the name is the `ServerName` rustls hands the verifier.
    identity_name: Option<String>,
    outcome: VerifySlot,
    /// Armed once the server's TLS 1.3 CertificateVerify is accepted, so
    /// the client's final flight waits for the socket's first use
    /// (flight.rs).
    flight: Arc<flight::FlightGate>,
}

impl ServerCertVerifier for NodeCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let verdict = self.verdict(end_entity, intermediates, server_name, now);
        *self.outcome.lock().unwrap_or_else(|e| e.into_inner()) = match &verdict {
            Ok(()) => None,
            Err((failure, _)) => {
                // Only a name refusal carries the peer certificate to Node's
                // `err.cert`; a chain-build failure leaves it `{}` (measured
                // on v22.22.2). Carry the chain the connect path builds it
                // from, alongside the failure so `VerifyFailure` -- returned
                // by value from `verdict` -- stays small (#198).
                let chain = if failure.code == Some("ERR_TLS_CERT_ALTNAME_INVALID") {
                    std::iter::once(end_entity.as_ref().to_vec())
                        .chain(intermediates.iter().map(|c| c.as_ref().to_vec()))
                        .collect()
                } else {
                    Vec::new()
                };
                Some((failure.clone(), chain))
            }
        };
        match verdict {
            Ok(()) => Ok(ServerCertVerified::assertion()),
            Err(_) if self.advisory => Ok(ServerCertVerified::assertion()),
            Err((_, error)) => Err(error),
        }
    }

    // The handshake signature checks stay webpki's, in advisory mode too:
    // the server still has to prove it holds the certificate's key.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let valid = rustls::crypto::verify_tls13_signature(message, cert, dss, &self.supported)?;
        self.flight.arm();
        Ok(valid)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.supported.supported_schemes()
    }
}

impl NodeCertVerifier {
    /// [`check_server_identity`] on the name node checks: `identity_name`
    /// when the handshake ran on a placeholder, else `server_name`.
    fn check_server_identity(
        &self,
        server_name: &ServerName<'_>,
        der: &[u8],
    ) -> Result<(), VerifyFailure> {
        match &self.identity_name {
            Some(hostname) => check_hostname_identity(hostname, der),
            None => check_server_identity(server_name, der),
        }
    }

    /// Node's verdict on the presented chain, with the rustls error that
    /// aborts the handshake when it is a refusal. Precedence is OpenSSL's as
    /// Node surfaces it (the LAST error its verify callback sees wins, and
    /// the date check runs last): a certificate outside its validity period
    /// is `CERT_HAS_EXPIRED` / `CERT_NOT_YET_VALID` whatever else is wrong
    /// with it; then a leaf that fails OpenSSL's SSL-server purpose check
    /// ([`serves_tls`]) is `INVALID_PURPOSE`, a trusted-by-name one included
    /// (webpki reads no key usage, and a trusted leaf never reaches it); an
    /// untrusted chain is reported before the hostname is ever looked at;
    /// the hostname check runs only on a trusted chain.
    fn verdict(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        now: UnixTime,
    ) -> Result<(), (VerifyFailure, rustls::Error)> {
        if let Some(refused) = validity_refusal(end_entity, now) {
            return Err(refused);
        }
        if !serves_tls(end_entity.as_ref()) {
            return Err((
                VerifyFailure::named("INVALID_PURPOSE", "unsuitable certificate purpose"),
                CertificateError::InvalidPurpose.into(),
            ));
        }

        if self
            .trusted_leaves
            .iter()
            .any(|trusted| trusted.as_ref() == end_entity.as_ref())
        {
            if !self.check_name {
                return Ok(());
            }
            return self
                .check_server_identity(server_name, end_entity.as_ref())
                .map_err(|failure| (failure, CertificateError::NotValidForName.into()));
        }

        // What OpenSSL would build the chain from: the peer's intermediates
        // plus every certificate the process knows -- the user's non-anchor
        // certificates and, when a `ca` superseded them, the extra-CA bundle.
        let known: Vec<CertificateDer<'_>> = intermediates
            .iter()
            .cloned()
            .chain(self.trusted_non_anchors.iter().cloned())
            .chain(self.untrusted_known.iter().cloned())
            .collect();
        let classify = || {
            refused_anchor_failure(end_entity, &known, &self.refused_anchors).unwrap_or_else(|| {
                classify_unknown_issuer(end_entity, &known, &self.trusted_non_anchors)
            })
        };
        let error = match &self.inner {
            Some(inner) => {
                match inner.verify_server_cert(end_entity, &known, server_name, &[], now) {
                    // webpki matching the name is not Node's verdict: Node
                    // checks names only in checkServerIdentity, which also
                    // refuses some names webpki accepts (v22.23.5: a host
                    // that is an IP address only once the WHATWG host
                    // parser normalizes it, `0x7f.0x0.0x0.0x1`).
                    Ok(_) if self.check_name => {
                        return self
                            .check_server_identity(server_name, end_entity.as_ref())
                            .map_err(|failure| {
                                (failure, CertificateError::NotValidForName.into())
                            });
                    }
                    Ok(_) => return Ok(()),
                    Err(error) => error,
                }
            }
            None => return Err((classify(), CertificateError::UnknownIssuer.into())),
        };
        let failure = match &error {
            rustls::Error::InvalidCertificate(reason) => match reason {
                // webpki names the host only once the chain is trusted, and
                // insists on a subjectAltName where Node falls back to the
                // subject CN, so Node's check decides -- or, when the caller
                // brought its own checkServerIdentity, that function does.
                CertificateError::NotValidForName
                | CertificateError::NotValidForNameContext { .. } => {
                    if !self.check_name {
                        return Ok(());
                    }
                    return self
                        .check_server_identity(server_name, end_entity.as_ref())
                        .map_err(|failure| (failure, error));
                }
                CertificateError::UnknownIssuer => classify(),
                // webpki refuses a CA:TRUE leaf before it looks for an
                // issuer; OpenSSL reads the same chain as "nobody I trust
                // signed this".
                CertificateError::Other(other)
                    if other
                        .0
                        .downcast_ref::<webpki::Error>()
                        .is_some_and(|e| matches!(e, webpki::Error::CaUsedAsEndEntity)) =>
                {
                    classify()
                }
                reason => named_refusal(reason).unwrap_or_else(|| VerifyFailure {
                    code: None,
                    message: error.to_string(),
                }),
            },
            _ => VerifyFailure {
                code: None,
                message: error.to_string(),
            },
        };
        Err((failure, error))
    }
}

/// Node's TLS rules for a chain the NODE_EXTRA_CA_CERTS bundle anchors: the
/// second verdict the fetch transport takes on macOS when Apple's TLS policy
/// refused a chain its X.509 rules accept (`http_client::tls_config`). This
/// judges what that X.509 verdict does not -- the leaf's validity period,
/// its purpose, the host name -- over the bundle alone, and names a refusal
/// with node's code.
///
/// The bundle's self-signed certificates that can anchor a TLS server chain
/// (`can_anchor`) are its anchors, its self-signed certificates are trusted
/// by name when the server presents one, and the rest only complete a
/// chain.
#[derive(Debug)]
pub(crate) struct ExtraCaVerifier {
    inner: NodeCertVerifier,
}

/// What [`ExtraCaVerifier::judge`] says about a chain.
#[derive(Debug)]
pub(crate) enum ExtraCaVerdict {
    /// Node's rules accept the chain through the bundle.
    Accepted,
    /// Node's rules refuse it: node's failure.
    Refused(VerifyFailure),
    /// Nothing in the bundle anchors the chain: not this verifier's to judge.
    NotAnchored,
}

impl ExtraCaVerifier {
    /// The verifier for `certs`, the NODE_EXTRA_CA_CERTS bundle as
    /// `extra_ca_certs` loaded it; `None` when the bundle holds no
    /// self-signed certificate (nothing in it can anchor a chain or be
    /// trusted by name), or, never in practice, when webpki will not build
    /// over it.
    pub(crate) fn new(certs: &[CertificateDer<'static>]) -> Option<Self> {
        let (self_signed, non_anchors): (Vec<_>, Vec<_>) = certs
            .iter()
            .cloned()
            .partition(|c| is_self_signed(c.as_ref()));
        if self_signed.is_empty() {
            return None;
        }
        let mut root_store = rustls::RootCertStore::empty();
        for cert in self_signed.iter().filter(|c| can_anchor(c.as_ref())) {
            let _ = root_store.add(cert.clone());
        }
        let provider = node_crypto_provider();
        let inner = if root_store.is_empty() {
            None
        } else {
            Some(
                rustls::client::WebPkiServerVerifier::builder_with_provider(
                    Arc::new(root_store),
                    Arc::clone(&provider),
                )
                .build()
                .ok()?,
            )
        };
        Some(Self {
            inner: NodeCertVerifier {
                inner,
                supported: provider.signature_verification_algorithms,
                trusted_leaves: self_signed,
                trusted_non_anchors: non_anchors,
                untrusted_known: Vec::new(),
                // A chain that ends at a bundle certificate that is no
                // anchor is `NotAnchored` (`judge`): not this verifier's.
                refused_anchors: Vec::new(),
                advisory: false,
                check_name: true,
                identity_name: None,
                outcome: Arc::new(Mutex::new(None)),
                // No tls.connect transport holds on it: these clients
                // (fetch, the installer) send their flight as rustls does.
                flight: Arc::default(),
            },
        })
    }

    /// Node's verdict on a chain, in the order node surfaces OpenSSL's
    /// ([`NodeCertVerifier::verdict`]): the leaf's validity period (checked
    /// last by OpenSSL, so it wins), then its purpose, then the chain, and
    /// the host name only once the chain is trusted. `NotAnchored` when
    /// webpki finds no anchor in the bundle.
    pub(crate) fn judge(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        now: UnixTime,
    ) -> ExtraCaVerdict {
        match self
            .inner
            .verdict(end_entity, intermediates, server_name, now)
        {
            Ok(()) => ExtraCaVerdict::Accepted,
            Err((_, error)) if is_unknown_issuer(&error) => ExtraCaVerdict::NotAnchored,
            Err((failure, _)) => ExtraCaVerdict::Refused(failure),
        }
    }
}

/// Whether `error` is webpki failing to reach a trust anchor: `UnknownIssuer`,
/// or the `CaUsedAsEndEntity` a CA:TRUE leaf draws before any issuer is
/// looked for, which [`NodeCertVerifier::verdict`] reads the same way.
fn is_unknown_issuer(error: &rustls::Error) -> bool {
    match error {
        rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer) => true,
        rustls::Error::InvalidCertificate(CertificateError::Other(other)) => other
            .0
            .downcast_ref::<webpki::Error>()
            .is_some_and(|e| matches!(e, webpki::Error::CaUsedAsEndEntity)),
        _ => false,
    }
}

/// Whether OpenSSL's SSL-server purpose check passes a leaf
/// (check_purpose_ssl_server in crypto/x509/v3_purp.c): an extended key
/// usage, if present, allows a TLS server ([`eku_allows_tls_server`]); a key
/// usage, if present, allows digitalSignature, keyEncipherment or
/// keyAgreement; a Netscape certificate type, if present, includes an SSL
/// server. Node refuses a leaf that fails it with `INVALID_PURPOSE` -- a
/// clientAuth-only extended key usage, a nonRepudiation-only key usage, and a
/// self-signed clientAuth certificate served as itself, measured on
/// v22.22.2.
fn serves_tls(der: &[u8]) -> bool {
    let Ok((_, cert)) = parse_x509_certificate(der) else {
        return false;
    };
    let eku = match cert.extended_key_usage() {
        Ok(eku) => eku.is_none_or(|eku| eku_allows_tls_server(eku.value)),
        Err(_) => false,
    };
    let ku = match cert.key_usage() {
        Ok(ku) => ku.is_none_or(|ku| {
            ku.value.digital_signature() || ku.value.key_encipherment() || ku.value.key_agreement()
        }),
        Err(_) => false,
    };
    let ns = cert
        .extensions()
        .iter()
        .all(|ext| match ext.parsed_extension() {
            x509_parser::extensions::ParsedExtension::NSCertType(kind) => kind.ssl_server(),
            _ => true,
        });
    eku && ku && ns
}

/// OpenSSL's extended-key-usage rule for every certificate in a TLS server
/// chain, the trust anchor included (xku_reject with XKU_SSL_SERVER |
/// XKU_SGC): serverAuth, or one of the two Server Gated Crypto purposes.
/// anyExtendedKeyUsage alone does not pass. Node refuses a chain under a
/// root whose extended key usage is clientAuth only with `INVALID_PURPOSE`
/// (measured on v22.22.2).
fn eku_allows_tls_server(eku: &x509_parser::extensions::ExtendedKeyUsage<'_>) -> bool {
    // msSGC (Microsoft) and nsSGC (Netscape).
    const SGC: [&[u64]; 2] = [
        &[1, 3, 6, 1, 4, 1, 311, 10, 3, 3],
        &[2, 16, 840, 1, 113730, 4, 1],
    ];
    eku.server_auth
        || eku.other.iter().any(|oid| {
            oid.iter().is_some_and(|arcs| {
                let arcs: Vec<u64> = arcs.collect();
                SGC.contains(&arcs.as_slice())
            })
        })
}

/// Whether OpenSSL takes `der` as the trust anchor of a TLS server chain, as
/// far as the extensions a modern certificate carries decide it: its
/// `X509_check_ca` is non-zero (check_ca in crypto/x509/v3_purp.c) -- a key
/// usage without keyCertSign never is; a basicConstraints extension decides
/// by its CA flag; without one, a v1 certificate, or one with a key usage (so
/// allowing keyCertSign), is -- and its extended key usage, if present,
/// allows a TLS server ([`eku_allows_tls_server`]). The Netscape
/// certificate-type branch of check_ca is not followed: such a certificate
/// anchors nothing here, which errs toward refusing. A leaf signed with the
/// key of a CA:FALSE, digitalSignature-only self-signed certificate is
/// refused (measured on v22.22.2: OpenSSL's "key usage does not include
/// certificate signing").
fn can_anchor(der: &[u8]) -> bool {
    anchor_refusal(der, ChainPurpose::Server).is_none()
}

/// Which peer a chain is verified for: a client verifies a TLS server's
/// chain, a server (`requestCert`) a TLS client's. It decides which
/// extended key usage a trust anchor has to allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChainPurpose {
    Server,
    Client,
}

/// Why OpenSSL does not take the self-signed `der` as the trust anchor of a
/// chain verified for `purpose` ([`can_anchor`]'s rules), as Node names it;
/// None when it does. webpki reads none of an anchor's extensions, so
/// without this a chain under such a certificate would verify. Measured on
/// v22.22.2, a leaf signed by a self-signed `ca` certificate, both ways
/// round (a client verifying its server, a server its client):
///
/// - a key usage without keyCertSign -- with CA:TRUE, with CA:FALSE, with no
///   basicConstraints, with or without an extended key usage -- is code
///   `UNSPECIFIED`, "key usage does not include certificate signing" (Node
///   has no name for X509_V_ERR_KEYUSAGE_NO_CERTSIGN);
/// - CA:FALSE with no key usage, no basicConstraints and no key usage, and
///   an extended key usage that does not allow the purpose (clientAuth only
///   under a server chain, serverAuth only under a client chain) are
///   `INVALID_PURPOSE`, "unsuitable certificate purpose".
///
/// An extension that will not parse is refused under the second name, which
/// errs toward refusing.
pub(crate) fn anchor_refusal(der: &[u8], purpose: ChainPurpose) -> Option<VerifyFailure> {
    let unsuitable = || VerifyFailure::named("INVALID_PURPOSE", "unsuitable certificate purpose");
    let Ok((_, cert)) = parse_x509_certificate(der) else {
        return Some(unsuitable());
    };
    let Ok(key_usage) = cert.key_usage() else {
        return Some(unsuitable());
    };
    if key_usage
        .as_ref()
        .is_some_and(|ku| !ku.value.key_cert_sign())
    {
        return Some(VerifyFailure::named(
            "UNSPECIFIED",
            "key usage does not include certificate signing",
        ));
    }
    match cert.extended_key_usage() {
        Ok(Some(eku)) => {
            let allowed = match purpose {
                ChainPurpose::Server => eku_allows_tls_server(eku.value),
                ChainPurpose::Client => eku.value.client_auth,
            };
            if !allowed {
                return Some(unsuitable());
            }
        }
        Ok(None) => {}
        Err(_) => return Some(unsuitable()),
    }
    let is_ca = match cert.basic_constraints() {
        Ok(Some(constraints)) => constraints.value.ca,
        Ok(None) => cert.version().0 == 0 || key_usage.is_some(),
        Err(_) => false,
    };
    if is_ca { None } else { Some(unsuitable()) }
}

/// One of the user's self-signed certificates that is not taken as a trust
/// anchor, with Node's name for a chain that ends at it.
pub(crate) type RefusedAnchor = (CertificateDer<'static>, VerifyFailure);

/// Offer one of the user's certificates (`ca`, a replaced default store,
/// NODE_EXTRA_CA_CERTS, a pfx's CAs) to `root_store` as an anchor for
/// chains verified for `purpose`. Only a self-signed one anchors a chain
/// (see `NodeCertVerifier::trusted_non_anchors`), and only one OpenSSL takes
/// as a CA for that purpose ([`anchor_refusal`]): the others are kept in
/// `refused`, so a chain that ends at one is named as Node names it.
pub(crate) fn add_user_anchor(
    root_store: &mut rustls::RootCertStore,
    refused: &mut Vec<RefusedAnchor>,
    cert: &CertificateDer<'static>,
    purpose: ChainPurpose,
) {
    if !is_self_signed(cert.as_ref()) {
        return;
    }
    match anchor_refusal(cert.as_ref(), purpose) {
        // One webpki will not take is still trusted by name, through
        // `trusted_leaves`.
        None => {
            let _ = root_store.add(cert.clone());
        }
        Some(failure) => refused.push((cert.clone(), failure)),
    }
}

/// Node's name for a chain that builds to one of the user's certificates
/// that is no trust anchor (`refused`): the chain is followed by name from
/// `end_entity` through `pool`, as [`classify_unknown_issuer`] follows it,
/// and its top's issuer looked up among them. None when it ends elsewhere.
pub(crate) fn refused_anchor_failure(
    end_entity: &CertificateDer<'_>,
    pool: &[CertificateDer<'_>],
    refused: &[RefusedAnchor],
) -> Option<VerifyFailure> {
    if refused.is_empty() {
        return None;
    }
    let parsed = parse_pool(pool);
    let (_, leaf) = parse_x509_certificate(end_entity.as_ref()).ok()?;
    let (top, _) = chain_top(&leaf, &parsed);
    let issuer = top.issuer().as_raw();
    refused.iter().find_map(|(der, failure)| {
        let (_, anchor) = parse_x509_certificate(der.as_ref()).ok()?;
        (anchor.subject().as_raw() == issuer).then(|| failure.clone())
    })
}

/// The certificates of `pool` that parse.
fn parse_pool<'a>(pool: &'a [CertificateDer<'_>]) -> Vec<X509Certificate<'a>> {
    pool.iter()
        .filter_map(|der| {
            parse_x509_certificate(der.as_ref())
                .ok()
                .map(|(_, cert)| cert)
        })
        .collect()
}

/// The top of the chain OpenSSL would build by name from `leaf` through
/// `parsed` -- each issuer looked up by subject until a self-signed
/// certificate, a missing issuer, or as many steps as `parsed` holds (which
/// ends a loop of names) -- and the chain's depth, the leaf counted as 1.
/// [`refused_anchor_failure`] and [`classify_unknown_issuer`] both read it.
fn chain_top<'c, 'a>(
    leaf: &'c X509Certificate<'a>,
    parsed: &'c [X509Certificate<'a>],
) -> (&'c X509Certificate<'a>, usize) {
    let mut top = leaf;
    let mut depth = 1usize;
    while top.subject().as_raw() != top.issuer().as_raw() && depth <= parsed.len() {
        let issuer = top.issuer().as_raw();
        let Some(next) = parsed.iter().find(|c| c.subject().as_raw() == issuer) else {
            break;
        };
        top = next;
        depth += 1;
    }
    (top, depth)
}

/// Whether a certificate is its own issuer (subject == issuer, byte for
/// byte) -- the shape OpenSSL will accept as a trust anchor.
pub(crate) fn is_self_signed(der: &[u8]) -> bool {
    parse_x509_certificate(der)
        .ok()
        .is_some_and(|(_, cert)| cert.subject().as_raw() == cert.issuer().as_raw())
}

/// OpenSSL's name for an issuer it could not find, read off the chain it
/// would have built from `pool` (the peer's intermediates plus what the
/// process knows). A self-signed
/// top is `SELF_SIGNED_CERT_IN_CHAIN`, or `DEPTH_ZERO_SELF_SIGNED_CERT` when
/// the leaf is that top; a top that is one of the user's own non-anchor
/// certificates is `UNABLE_TO_GET_ISSUER_CERT` (it is in the store, its
/// issuer is not); otherwise a lone leaf is `UNABLE_TO_VERIFY_LEAF_SIGNATURE`
/// and a longer chain `UNABLE_TO_GET_ISSUER_CERT_LOCALLY`. All five measured
/// on v22.22.2.
fn classify_unknown_issuer(
    end_entity: &CertificateDer<'_>,
    pool: &[CertificateDer<'_>],
    trusted_non_anchors: &[CertificateDer<'static>],
) -> VerifyFailure {
    let parsed = parse_pool(pool);
    let Ok((_, leaf)) = parse_x509_certificate(end_entity.as_ref()) else {
        return VerifyFailure::named(
            "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
            "unable to verify the first certificate",
        );
    };
    let self_signed =
        |cert: &X509Certificate<'_>| cert.subject().as_raw() == cert.issuer().as_raw();
    let (top, depth) = chain_top(&leaf, &parsed);
    let top_is_users = trusted_non_anchors.iter().any(|c| {
        parse_x509_certificate(c.as_ref())
            .ok()
            .is_some_and(|(_, user)| user.tbs_certificate.as_ref() == top.tbs_certificate.as_ref())
    });
    match (self_signed(top), depth) {
        (true, 1) => VerifyFailure::named("DEPTH_ZERO_SELF_SIGNED_CERT", "self-signed certificate"),
        (true, _) => VerifyFailure::named(
            "SELF_SIGNED_CERT_IN_CHAIN",
            "self-signed certificate in certificate chain",
        ),
        (false, _) if top_is_users => VerifyFailure::named(
            "UNABLE_TO_GET_ISSUER_CERT",
            "unable to get issuer certificate",
        ),
        (false, 1) => VerifyFailure::named(
            "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
            "unable to verify the first certificate",
        ),
        (false, _) => VerifyFailure::named(
            "UNABLE_TO_GET_ISSUER_CERT_LOCALLY",
            "unable to get local issuer certificate",
        ),
    }
}

// --------------------------------------------- tls.checkServerIdentity port

/// What Node's `checkServerIdentity` reads off a peer certificate (see
/// `names::HostIdentity`): the DNS names and addresses of its
/// subjectAltName, read entry by entry off the DER, and its subject CN.
type CertIdentity = names::HostIdentity;

#[cfg(test)]
impl names::HostIdentity {
    /// From the two fields as Node's `checkServerIdentity` sees them on a
    /// certificate object: the `subjectaltname` text split as it splits it
    /// (`', '`-separated, JSON-quoted entries unquoted; `DNS:` and
    /// `IP Address:` entries kept, everything else ignored), and the CN
    /// values.
    fn from_node_shape(alt_names: Option<&str>, cn: Vec<String>) -> Self {
        let mut dns_names = Vec::new();
        let mut ips = Vec::new();
        if let Some(alt) = alt_names.filter(|a| !a.is_empty()) {
            for name in split_escaped_alt_names(alt) {
                if let Some(dns) = name.strip_prefix("DNS:") {
                    dns_names.push(dns.to_string());
                } else if let Some(ip) = name.strip_prefix("IP Address:") {
                    ips.push(names::canonicalize_ip(ip).unwrap_or_default());
                }
            }
        }
        Self {
            alt_names: alt_names.filter(|a| !a.is_empty()).map(str::to_string),
            dns_names,
            ips,
            cn: (!cn.is_empty()).then_some(cn),
        }
    }
}

/// Node's `splitEscapedAltNames` (and its plain `split(', ')` when there
/// is no quote), for the node-shape test constructor.
#[cfg(test)]
fn split_escaped_alt_names(alt: &str) -> Vec<String> {
    if !alt.contains('"') {
        return alt.split(", ").map(str::to_string).collect();
    }
    let mut out = Vec::new();
    let mut current = String::new();
    let mut rest = alt;
    while !rest.is_empty() {
        let sep = rest.find(',');
        let quote = rest.find('"');
        match (quote, sep) {
            (Some(q), s) if s.is_none_or(|s| q < s) => {
                current.push_str(&rest[..q]);
                let literal: String = {
                    let mut end = q + 1;
                    let bytes = rest.as_bytes();
                    while end < bytes.len() && bytes[end] != b'"' {
                        end += if bytes[end] == b'\\' { 2 } else { 1 };
                    }
                    rest[q..=end.min(bytes.len() - 1)].to_string()
                };
                let text: String = serde_json::from_str(&literal).unwrap_or_default();
                current.push_str(&text);
                rest = &rest[q + literal.len()..];
            }
            (_, Some(s)) => {
                current.push_str(&rest[..s]);
                out.push(std::mem::take(&mut current));
                rest = rest.get(s + 2..).unwrap_or("");
            }
            _ => {
                current.push_str(rest);
                rest = "";
            }
        }
    }
    out.push(current);
    out
}

/// Node's `unfqdn`: one trailing dot removed.
fn unfqdn(host: &str) -> &str {
    host.strip_suffix('.').unwrap_or(host)
}

/// Node's `splitHost`: labels of the un-dotted name, A-Z lower-cased (Node
/// lower-cases nothing else: `toLowerCase()` is locale-sensitive).
fn split_host(host: &str) -> Vec<String> {
    unfqdn(host)
        .to_ascii_lowercase()
        .split('.')
        .map(str::to_string)
        .collect()
}

/// Node's `check(hostParts, pattern, wildcards)`, label for label.
fn host_matches(host_parts: &[String], pattern: &str, wildcards: bool) -> bool {
    if pattern.is_empty() {
        return false;
    }
    let pattern_parts = split_host(pattern);
    if host_parts.len() != pattern_parts.len() {
        return false;
    }
    // Pattern has empty components, e.g. "bad..example.com".
    if pattern_parts.iter().any(|p| p.is_empty()) {
        return false;
    }
    // RFC 6125 allows IDNA U-labels (Unicode) in A-labels (ASCII) in a
    // wildcard pattern, but rejects wildcard in a U-label.
    let is_bad = |s: &str| s.chars().any(|c| !('\u{21}'..='\u{7f}').contains(&c));
    if pattern_parts.iter().any(|p| is_bad(p)) {
        return false;
    }
    // Check host parts from right to left first.
    for i in (1..host_parts.len()).rev() {
        if host_parts[i] != pattern_parts[i] {
            return false;
        }
    }
    let host_subdomain = &host_parts[0];
    let pattern_subdomain = &pattern_parts[0];
    let pattern_subdomain_parts: Vec<&str> = pattern_subdomain.split('*').collect();
    // Short-circuit when the subdomain does not contain a wildcard. RFC 6125
    // does not allow wildcard substitution for components containing IDNA
    // A-labels (Punycode) so match those exactly.
    if pattern_subdomain_parts.len() == 1 || pattern_subdomain.contains("xn--") {
        return host_subdomain == pattern_subdomain;
    }
    if !wildcards {
        return false;
    }
    // More than one wildcard is always wrong.
    if pattern_subdomain_parts.len() > 2 {
        return false;
    }
    // *.tld wildcards are not allowed.
    if pattern_parts.len() <= 2 {
        return false;
    }
    let (prefix, suffix) = (pattern_subdomain_parts[0], pattern_subdomain_parts[1]);
    if prefix.len() + suffix.len() > host_subdomain.len() {
        return false;
    }
    host_subdomain.starts_with(prefix) && host_subdomain.ends_with(suffix)
}

/// Node's `domainToASCII` (lib/internal/url.js): the host as the WHATWG
/// host parser spells it -- IDNA, lower case, a numeric IPv4 spelling made
/// dotted-decimal -- or "" when the parser rejects it.
///
/// Node (src/node_url.cc `DomainToASCII`) parses a throwaway `ws://x` with
/// ada and runs the name through its `hostname` setter, which does more than
/// a bare host parser: ASCII tabs and newlines are removed first, the host
/// ends at the first `/`, `?`, `#` or backslash (`a/b` is `a`), and a `:`
/// outside brackets fails the setter (`a:1` is ""). This is the same ada
/// call (the crate oam_engine's `domain_via_host_parser` uses behind
/// `url.domainToASCII`), so the IDNA rules are node's too: node 26's ada 4
/// passes an ASCII `xn--` label through undecoded (`xn--a` is `xn--a`, where
/// ada 3 and servo `url` refused it) and applies the Bidi rule. The unit test
/// `domain_to_ascii_is_nodes_hostname_setter` pins it to node v26.13.1's
/// answers. It matters because a name rustls refuses reaches
/// `check_identity` as given (`client_handshake`): `a/b` against `DNS:a`
/// matches, as in node.
fn domain_to_ascii(host: &str) -> String {
    let Ok(mut url) = ada_url::Url::parse("ws://x", None) else {
        return String::new();
    };
    if url.set_hostname(Some(host)).is_err() {
        return String::new();
    }
    url.hostname().to_owned()
}

/// Node's `checkServerIdentity(hostname, cert)` (lib/tls.js, v22.23.5):
/// None when the name matches, else the `reason` its
/// `ERR_TLS_CERT_ALTNAME_INVALID` carries.
fn check_identity(hostname: &str, identity: &CertIdentity) -> Option<String> {
    // v22.23.5 (CVE-2026-48618, node 2197a47) matches DNS names against the
    // host's WHATWG spelling; v22.22.2 matched the raw host.
    let hostname_ascii = domain_to_ascii(hostname);
    let hostname = unfqdn(hostname);
    let hostname_ascii = unfqdn(&hostname_ascii);
    let hostname_ip = names::canonicalize_ip(hostname);
    // v22.23.5 (CVE-2026-106069, node d766356): a host that is an IP address
    // only once normalized (`5`, `127.1`, `0x7f.0x0.0x0.0x1`) is refused --
    // the resolver may read it as another address. v22.22.2 matched it as a
    // DNS name. (The parser spells an IPv6 host bracketed, which net.isIP
    // refuses, so only an IPv4 spelling can trip this.)
    if hostname_ip.is_none() && names::canonicalize_ip(hostname_ascii).is_some() {
        return Some("Host is a non-canonical IP address".to_string());
    }
    // `subject.CN` as Node tests it: one value is there when it is not
    // empty; several (an array) always are.
    let cn: &[String] = identity.cn.as_deref().unwrap_or(&[]);
    let has_cn = cn.len() > 1 || cn.first().is_some_and(|c| !c.is_empty());
    // An IP literal is matched as written (node beb4cd4): domainToASCII("::1")
    // is "".
    let (valid, reason) = if let Some(wanted) = hostname_ip {
        (
            identity.ips.contains(&wanted),
            format!(
                "IP: {hostname} is not in the cert's list: {}",
                identity.ips.join(", ")
            ),
        )
    } else if !identity.dns_names.is_empty() || has_cn {
        let host_parts = split_host(hostname_ascii);
        if !identity.dns_names.is_empty() {
            (
                identity
                    .dns_names
                    .iter()
                    .any(|pattern| host_matches(&host_parts, pattern, true)),
                format!(
                    "Host: {hostname}. is not in the cert's altnames: {}",
                    identity.alt_names.as_deref().unwrap_or("")
                ),
            )
        } else {
            // Match against Common Name only if no supported identifiers exist.
            (
                cn.iter()
                    .any(|pattern| host_matches(&host_parts, pattern, true)),
                format!("Host: {hostname}. is not cert's CN: {}", cn.join(",")),
            )
        }
    } else {
        (false, "Cert does not contain a DNS name".to_string())
    };
    if valid { None } else { Some(reason) }
}

/// The hostname check on a certificate the chain check accepted, as the
/// `ERR_TLS_CERT_ALTNAME_INVALID` Node raises from `checkServerIdentity`.
fn check_server_identity(server_name: &ServerName<'_>, der: &[u8]) -> Result<(), VerifyFailure> {
    let hostname = match server_name {
        ServerName::DnsName(dns) => dns.as_ref().to_string(),
        ServerName::IpAddress(ip) => match std::net::IpAddr::from(*ip) {
            std::net::IpAddr::V4(v4) => names::ip_text(&v4.octets()).unwrap_or_default(),
            std::net::IpAddr::V6(v6) => names::ip_text(&v6.octets()).unwrap_or_default(),
        },
        _ => String::new(),
    };
    check_hostname_identity(&hostname, der)
}

/// [`check_server_identity`] on a host name as the caller gave it.
fn check_hostname_identity(hostname: &str, der: &[u8]) -> Result<(), VerifyFailure> {
    match check_identity(hostname, &CertIdentity::from_der(der)) {
        None => Ok(()),
        Some(reason) => Err(VerifyFailure {
            code: Some("ERR_TLS_CERT_ALTNAME_INVALID"),
            message: format!("Hostname/IP does not match certificate's altnames: {reason}"),
        }),
    }
}

// ----------------------------------------------------------- crypto provider

/// The cipher suites oam offers and accepts, in Node's order of preference.
///
/// rustls's ring provider lists its suites AES-256 first under both protocol
/// versions. Node's OpenSSL runs on `tls.DEFAULT_CIPHERS`, which
/// `openssl ciphers -v` expands to TLS 1.3's `TLS_AES_256_GCM_SHA384`,
/// `TLS_CHACHA20_POLY1305_SHA256`, `TLS_AES_128_GCM_SHA256` and, for TLS 1.2,
/// the ECDHE AES-128-GCM suites before the AES-256-GCM ones, with CHACHA20
/// last (from the list's `HIGH` tail). The order is what a client offers
/// and -- under `honorCipherOrder`, a server's default -- what a server
/// picks by, so it decides what `getCipher()` reports on a pinned TLS 1.2
/// handshake between two oam peers: `ECDHE-RSA-AES128-GCM-SHA256`, as
/// between two Node peers (measured on v22.22.2; rustls's own order gave
/// `ECDHE-RSA-AES256-GCM-SHA384`, #144). The set is ring's whole set,
/// nothing dropped or added. Every client and server config in this crate
/// is built on this provider by name, so the process-wide default --
/// installed by `CoreRuntime::new`, or by `oam install`'s own client,
/// whichever runs first -- never decides an order.
///
/// The key-exchange groups are Node v26's default pair first -- the
/// X25519MLKEM768 hybrid (mlkem_kx.rs; ring has no ML-KEM), then X25519 --
/// followed by ring's P-256 and P-384. A client offers them in that order and
/// sends key shares for the first two (the hybrid's X25519 half doubles as
/// the X25519 share), as OpenSSL 3.5's default does; a server takes the
/// first group in the client's list it has. So two oam peers, or oam and
/// Node v26, agree the hybrid, and a peer without it gets X25519 with no
/// HelloRetryRequest. The hybrid is TLS 1.3 only; a TLS 1.2 handshake
/// offers the three classical groups.
pub fn node_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: OnceLock<Arc<rustls::crypto::CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| Arc::new(node_crypto_provider_value())))
}

/// `node_crypto_provider` by value, as `CryptoProvider::install_default`
/// takes it.
pub fn node_crypto_provider_value() -> rustls::crypto::CryptoProvider {
    use rustls::crypto::ring::cipher_suite as ring;
    rustls::crypto::CryptoProvider {
        cipher_suites: vec![
            // TLS 1.3: tls.DEFAULT_CIPHERS' first three entries.
            ring::TLS13_AES_256_GCM_SHA384,
            ring::TLS13_CHACHA20_POLY1305_SHA256,
            ring::TLS13_AES_128_GCM_SHA256,
            // TLS 1.2: the list's ECDHE AES-GCM entries in its order, then
            // the CHACHA20 pair as `HIGH` orders it.
            ring::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
            ring::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
            ring::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
            ring::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
            ring::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
            ring::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
        ],
        kx_groups: std::iter::once(mlkem_kx::X25519MLKEM768)
            .chain(rustls::crypto::ring::ALL_KX_GROUPS.iter().copied())
            .collect(),
        ..rustls::crypto::ring::default_provider()
    }
}

// ------------------------------------------------------------- client config

/// A rank for the four TLS version names Node accepts, low to high. The JS
/// layer validates the strings (an unknown one throws
/// `ERR_TLS_INVALID_PROTOCOL_VERSION` before the op is spawned) and resolves
/// `secureProtocol`, so a name here is expected valid; an unknown one is still
/// treated as "no usable version" rather than trusted.
fn tls_version_rank(name: &str) -> Option<u8> {
    match name {
        "TLSv1" => Some(1),
        "TLSv1.1" => Some(2),
        "TLSv1.2" => Some(3),
        "TLSv1.3" => Some(4),
        _ => None,
    }
}

/// The rustls protocol-version set for Node's `minVersion` / `maxVersion`
/// (each `None` = Node's default: min `TLSv1.2`, max `TLSv1.3`). rustls offers
/// only TLS 1.2 and 1.3, so the floor is clamped up to 1.2 -- observationally
/// identical to Node, whose openssl also negotiates the highest version both
/// peers allow (a requested 1.0/1.1 floor changes nothing when the peer speaks
/// 1.2+; measured). An effective range with no version at or above 1.2 (a
/// `maxVersion` of `TLSv1`/`TLSv1.1`, or `min > max`) has nothing rustls can
/// offer: `Err`, which the caller reports as Node's
/// `ERR_SSL_NO_PROTOCOLS_AVAILABLE`. The slice is high-to-low, matching
/// rustls's own `ALL_VERSIONS` order.
pub(crate) fn protocol_versions(
    min_version: Option<&str>,
    max_version: Option<&str>,
) -> Result<Vec<&'static rustls::SupportedProtocolVersion>, String> {
    let min = match min_version {
        Some(name) => tls_version_rank(name).ok_or("no protocols available")?,
        None => 3, // TLSv1.2
    };
    let max = match max_version {
        Some(name) => tls_version_rank(name).ok_or("no protocols available")?,
        None => 4, // TLSv1.3
    };
    let floor = min.max(3); // rustls cannot offer below TLS 1.2
    if max < floor {
        return Err("no protocols available".into());
    }
    let mut versions = Vec::with_capacity(2);
    if (floor..=max).contains(&4) {
        versions.push(&rustls::version::TLS13);
    }
    if (floor..=max).contains(&3) {
        versions.push(&rustls::version::TLS12);
    }
    Ok(versions)
}

/// Build a rustls ClientConfig from optional PEM-encoded CA certs. Trust is
/// the `ca` option alone when given, else the Mozilla root store plus the
/// NODE_EXTRA_CA_CERTS bundle -- `ca` replaces the extras rather than
/// adding to them, as in Node (measured). The returned slot is where the
/// verifier leaves its verdict.
fn build_client_config(
    ca_pem: Option<&str>,
    identity: Option<&ClientContext>,
    reject_unauthorized: bool,
    check_name: bool,
    identity_name: Option<String>,
    versions: &[&'static rustls::SupportedProtocolVersion],
    flight: Arc<flight::FlightGate>,
) -> Result<(rustls::ClientConfig, VerifySlot), String> {
    let mut root_store = rustls::RootCertStore::empty();
    let extras = extra_ca_certs();

    // The user's certificates: only a self-signed one that OpenSSL takes as
    // a CA anchors a chain (see `trusted_non_anchors`, `add_user_anchor`);
    // every one is trusted by name as a leaf.
    let mut refused_anchors: Vec<RefusedAnchor> = Vec::new();
    let (mut trusted_leaves, untrusted_known) = if let Some(ca) = ca_pem {
        // What parses, the rest ignored, as the server side and the peer
        // certificate payload read the same option (`ca_certificates`): one
        // section that will not decode, or a certificate webpki will not
        // take as an anchor, does not fail the connection.
        let certs = server::ca_certificates(&[ca.to_string()]);
        for cert in &certs {
            add_user_anchor(
                &mut root_store,
                &mut refused_anchors,
                cert,
                ChainPurpose::Server,
            );
        }
        (certs, extras.certs.clone())
    } else if let Some(override_certs) = default_ca_override() {
        // `tls.setDefaultCACertificates` replaced the process store (#199): a
        // connection with no `ca` of its own trusts exactly these -- an empty
        // override trusting nothing -- in place of the bundled roots and
        // NODE_EXTRA_CA_CERTS. A self-signed one anchors a chain; every one
        // is trusted by name as a leaf, as the `ca` option's are.
        for cert in &override_certs {
            add_user_anchor(
                &mut root_store,
                &mut refused_anchors,
                cert,
                ChainPurpose::Server,
            );
        }
        (override_certs, Vec::new())
    } else {
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        for cert in &extras.certs {
            add_user_anchor(
                &mut root_store,
                &mut refused_anchors,
                cert,
                ChainPurpose::Server,
            );
        }
        (extras.certs.clone(), Vec::new())
    };
    // A pfx's CA certificates join the store, as the `ca` option's do (Node's
    // LoadPKCS12 adds them to the context's certificate store).
    for cert in identity.map(|c| c.pfx_cas.as_slice()).unwrap_or_default() {
        add_user_anchor(
            &mut root_store,
            &mut refused_anchors,
            cert,
            ChainPurpose::Server,
        );
        trusted_leaves.push(cert.clone());
    }
    let trusted_non_anchors: Vec<CertificateDer<'static>> = trusted_leaves
        .iter()
        .filter(|c| !is_self_signed(c.as_ref()))
        .cloned()
        .collect();

    // Every piece of this config -- the chain verifier included -- is built
    // on the one provider, never on the process-wide default (which `oam
    // install`'s own client may have installed first).
    let provider = node_crypto_provider();
    let inner = if root_store.is_empty() {
        None
    } else {
        Some(
            rustls::client::WebPkiServerVerifier::builder_with_provider(
                Arc::new(root_store),
                Arc::clone(&provider),
            )
            .build()
            .map_err(|e| format!("tls verifier: {e}"))?,
        )
    };
    let outcome: VerifySlot = Arc::new(Mutex::new(None));
    let verifier = Arc::new(NodeCertVerifier {
        inner,
        supported: provider.signature_verification_algorithms,
        trusted_leaves,
        trusted_non_anchors,
        untrusted_known,
        refused_anchors,
        advisory: !reject_unauthorized,
        check_name,
        identity_name,
        outcome: outcome.clone(),
        flight,
    });
    // The suites go out in Node's order (`node_crypto_provider`); the
    // versions were narrowed by `protocol_versions`, which never leaves a
    // set no suite serves, so the builder's refusal cannot happen here.
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .map_err(|e| format!("tls client config: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier);

    let config = match identity.filter(|c| !c.identities.is_empty()) {
        Some(context) => builder
            .with_client_cert_resolver(Arc::new(ClientIdentities(context.identities.clone()))),
        None => builder.with_no_client_auth(),
    };
    Ok((config, outcome))
}

// ------------------------------------------------------------ client context

/// A client's secure context: the key, certificate and pfx options of
/// `tls.createSecureContext()` (which `tls.connect()` builds when it is not
/// given one), read the way Node reads them -- a passphrase-protected key or
/// a PKCS#12 bundle decrypted, a key that is not its certificate's refused --
/// once, when the context is built, with each key's chain completed from
/// the context's store as OpenSSL completes it (`chain.rs`).
#[derive(Debug)]
pub struct ClientContext {
    identities: Vec<Arc<rustls::sign::CertifiedKey>>,
    /// CA certificates a pfx brought, trusted as the `ca` option is.
    pfx_cas: Vec<CertificateDer<'static>>,
}

/// Build a client context, or the error Node's createSecureContext throws.
pub fn build_client_context(
    spec: &server::ServerContextSpec,
) -> Result<ClientContext, server::ContextError> {
    let loaded = server::load_identities(spec, &server::provider())?;
    Ok(ClientContext {
        identities: loaded.certified,
        pfx_cas: loaded.pfx_cas,
    })
}

pub fn register_client_context(
    registry: &TlsRegistry,
    ids: &std::sync::atomic::AtomicU64,
    context: ClientContext,
) -> u64 {
    let id = ids.fetch_add(1, Ordering::Relaxed);
    registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .client_contexts
        .insert(id, Arc::new(context));
    id
}

pub fn client_context(registry: &TlsRegistry, id: u64) -> Option<Arc<ClientContext>> {
    registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .client_contexts
        .get(&id)
        .cloned()
}

pub fn free_client_context(registry: &TlsRegistry, id: u64) {
    registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .client_contexts
        .remove(&id);
}

/// The client's certificates: the first whose key can sign with a scheme the
/// server accepts, as OpenSSL picks among a context's certificates.
#[derive(Debug)]
struct ClientIdentities(Vec<Arc<rustls::sign::CertifiedKey>>);

impl rustls::client::ResolvesClientCert for ClientIdentities {
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        sigschemes: &[rustls::SignatureScheme],
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        self.0
            .iter()
            .find(|identity| identity.key.choose_scheme(sigschemes).is_some())
            .cloned()
    }

    fn has_certs(&self) -> bool {
        !self.0.is_empty()
    }
}

// ------------------------------------------------------------ Node's names
// What rustls negotiated, spelled the way Node spells it (#138). Node reports
// OpenSSL's names -- "TLSv1.3" for the protocol, getCipher()'s OpenSSL `name`
// next to the IANA `standardName`, getEphemeralKeyInfo()'s { type, name,
// size } for the key-exchange group -- and code switches on them
// (`getProtocol() === 'TLSv1.3'`, cipher-name logs). rustls's Debug
// spellings ("TLSv1_3", "TLS13_AES_256_GCM_SHA384") never leave this module.

/// OpenSSL's name for a protocol version: what `socket.getProtocol()` and
/// `getCipher().version` report.
pub fn protocol_name(version: rustls::ProtocolVersion) -> String {
    use rustls::ProtocolVersion as V;
    match version {
        V::TLSv1_3 => "TLSv1.3".to_string(),
        V::TLSv1_2 => "TLSv1.2".to_string(),
        V::TLSv1_1 => "TLSv1.1".to_string(),
        V::TLSv1_0 => "TLSv1".to_string(),
        V::SSLv3 => "SSLv3".to_string(),
        other => format!("{other:?}"),
    }
}

/// (`name`, `standardName`) of a cipher suite as `socket.getCipher()` reports
/// them: OpenSSL's name and the IANA name. The table is every suite the ring
/// provider (with tls12) can negotiate; a TLS 1.3 suite has one name in both
/// columns, as in Node. Anything else -- unreachable today -- keeps rustls's
/// spelling rather than a guessed OpenSSL one.
pub fn cipher_names(suite: rustls::CipherSuite) -> (String, String) {
    use rustls::CipherSuite as S;
    let (name, standard) = match suite {
        S::TLS13_AES_128_GCM_SHA256 => ("TLS_AES_128_GCM_SHA256", "TLS_AES_128_GCM_SHA256"),
        S::TLS13_AES_256_GCM_SHA384 => ("TLS_AES_256_GCM_SHA384", "TLS_AES_256_GCM_SHA384"),
        S::TLS13_CHACHA20_POLY1305_SHA256 => (
            "TLS_CHACHA20_POLY1305_SHA256",
            "TLS_CHACHA20_POLY1305_SHA256",
        ),
        S::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256 => (
            "ECDHE-ECDSA-AES128-GCM-SHA256",
            "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
        ),
        S::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384 => (
            "ECDHE-ECDSA-AES256-GCM-SHA384",
            "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
        ),
        S::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256 => (
            "ECDHE-ECDSA-CHACHA20-POLY1305",
            "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
        ),
        S::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256 => (
            "ECDHE-RSA-AES128-GCM-SHA256",
            "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
        ),
        S::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384 => (
            "ECDHE-RSA-AES256-GCM-SHA384",
            "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
        ),
        S::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256 => (
            "ECDHE-RSA-CHACHA20-POLY1305",
            "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256",
        ),
        other => {
            let name = format!("{other:?}");
            return (name.clone(), name);
        }
    };
    (name.to_string(), standard.to_string())
}

/// `socket.getEphemeralKeyInfo()`'s { type, name, size } for a key-exchange
/// group, with OpenSSL's curve names and bit sizes (X25519 is 253 bits). A
/// hybrid group is `{ type: 'TLSGroup', name }` with no size, as Node v26
/// reports X25519MLKEM768 (measured on v26.13.1).
pub fn ephemeral_key_info(group: rustls::NamedGroup) -> Option<serde_json::Value> {
    use rustls::NamedGroup as G;
    let (name, size) = match group {
        G::X25519MLKEM768 => {
            return Some(serde_json::json!({ "type": "TLSGroup", "name": "X25519MLKEM768" }));
        }
        G::X25519 => ("X25519", 253),
        G::secp256r1 => ("prime256v1", 256),
        G::secp384r1 => ("secp384r1", 384),
        G::secp521r1 => ("secp521r1", 521),
        _ => return None,
    };
    Some(serde_json::json!({ "type": "ECDH", "name": name, "size": size }))
}

/// The peer's certificate chain as base64 DER, leaf first -- what the JS side
/// builds `getPeerCertificate()` and `getPeerX509Certificate()` from. None
/// when the peer sent no certificate (a server whose client sent none).
pub(crate) fn peer_certificates_b64(
    chain: Option<&[rustls::pki_types::CertificateDer<'static>]>,
) -> Option<Vec<String>> {
    use base64::Engine;
    let chain = chain?;
    if chain.is_empty() {
        return None;
    }
    Some(
        chain
            .iter()
            .map(|c| base64::engine::general_purpose::STANDARD.encode(c.as_ref()))
            .collect(),
    )
}

/// The base64 chains Node's `getPeerCertificate(true)` is built from for a
/// peer that presented `chain`: its own certificates (`peerCertificates`,
/// leaf first) and, from the last one, the issuers the context's store holds
/// (`storeIssuers` -- the `ca` option, or the default store, plus a pfx's
/// CAs). Shared by the accepted path and the name-refusal path (#198).
pub(crate) fn peer_cert_payload(
    chain: &[CertificateDer<'static>],
    ca_pem: Option<&str>,
    identity: Option<&ClientContext>,
) -> (Vec<String>, Vec<String>) {
    let peer = peer_certificates_b64(Some(chain)).unwrap_or_default();
    let ca = ca_pem.map(|pem| server::ca_certificates(&[pem.to_string()]));
    let default_store;
    let mut store: Vec<&CertificateDer<'static>> = match &ca {
        Some(ca) => ca.iter().collect(),
        None => {
            default_store = chain::default_store();
            default_store.iter().collect()
        }
    };
    if let Some(identity) = identity {
        store.extend(identity.pfx_cas.iter());
    }
    let issuers = chain::store_issuers(chain, &store, chain::unix_now());
    (
        peer,
        peer_certificates_b64(Some(&issuers)).unwrap_or_default(),
    )
}

/// [`tls_connect_pinned`] with no pin, no local bind and no ALPN: `host`
/// goes through getaddrinfo. Test-only; the engine always calls the pinned
/// form.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub async fn tls_connect(
    registry: TlsRegistry,
    ids: Arc<std::sync::atomic::AtomicU64>,
    host: String,
    port: u16,
    server_name: Option<String>,
    ca_pem: Option<String>,
    reject_unauthorized: bool,
    identity: Option<Arc<ClientContext>>,
    check_name: bool,
    min_version: Option<String>,
    max_version: Option<String>,
    attempt_timeout: std::time::Duration,
) -> OpOutcome {
    tls_connect_pinned(
        registry,
        ids,
        host,
        port,
        server_name,
        ca_pem,
        reject_unauthorized,
        identity,
        check_name,
        min_version,
        max_version,
        attempt_timeout,
        None,
        None,
        Vec::new(),
    )
    .await
}

/// `tls.connect`'s `ALPNProtocols` as the connect op carries it: a JSON array
/// of protocol names, each one byte per code point (a Buffer entry arrives
/// latin1-decoded). Each name is 1-255 bytes, the limits TLS puts on one.
pub fn parse_alpn_protocols(json: &str) -> Result<Vec<Vec<u8>>, String> {
    let names: Vec<String> = serde_json::from_str(json)
        .map_err(|e| format!("tlsConnect: malformed ALPNProtocols: {e}"))?;
    names
        .iter()
        .map(|name| {
            let bytes = name
                .chars()
                .map(|c| u8::try_from(u32::from(c)))
                .collect::<Result<Vec<u8>, _>>()
                .map_err(|_| "tlsConnect: an ALPN protocol name must be bytes".to_string())?;
            if bytes.is_empty() || bytes.len() > 255 {
                return Err("tlsConnect: an ALPN protocol name must be 1-255 bytes".to_string());
            }
            Ok(bytes)
        })
        .collect()
}

/// tls.connect: TCP connect + TLS handshake.
/// Returns Json {handle, protocol, cipher, cipherStandardName, authorized,
/// authorizationError, alpnProtocol, ephemeralKeyInfo?, peerCertificates?,
/// localAddr?, remoteAddr?} -- the names in Node's spelling (see above), the
/// verifier's verdict (`authorized` is whether the peer's certificate passed,
/// `authorizationError` its Node code or null), the peer chain as base64 DER
/// leaf first, and the address pair in the same shape as
/// [`crate::tcp::tcp_connect_pinned`]'s, so a TLSSocket can report
/// `address()`, `localPort` and the resolved `remoteAddress` the way a
/// net.Socket does. A certificate the verifier refuses (rejectUnauthorized
/// true) rejects with Node's code and message and nothing else -- no
/// syscall, no errno.
///
/// `pin` is the addresses JS resolved for `host`, standing in for
/// getaddrinfo, as [`crate::tcp::tcp_connect_pinned`] takes them. The server
/// name is still `server_name` or `host`, never an address from the pin.
/// `local` is the `localAddress` / `localPort` bind made before dialling.
/// `alpn` is `ALPNProtocols` in preference order (empty: none offered); the
/// protocol the server selected is the result's `alpnProtocol`.
#[allow(clippy::too_many_arguments)]
pub async fn tls_connect_pinned(
    registry: TlsRegistry,
    ids: Arc<std::sync::atomic::AtomicU64>,
    host: String,
    port: u16,
    server_name: Option<String>,
    ca_pem: Option<String>,
    reject_unauthorized: bool,
    identity: Option<Arc<ClientContext>>,
    check_name: bool,
    min_version: Option<String>,
    max_version: Option<String>,
    attempt_timeout: std::time::Duration,
    pin: Option<crate::net_connect::Pin>,
    local: Option<crate::net_connect::LocalBind>,
    alpn: Vec<Vec<u8>>,
) -> OpOutcome {
    let addr = format!("{host}:{port}");

    // Node connects the transport first and only sets the SSL handshake up once
    // the socket is open, so a closed port fails with `ECONNREFUSED` even when
    // the requested version range is itself empty (measured on v22). Connect,
    // then resolve the range: a range with no version rustls can offer surfaces
    // as Node's `ERR_SSL_NO_PROTOCOLS_AVAILABLE` -- the code its handshake setup
    // raises, asynchronously, once the peer is reachable -- and no handshake is
    // attempted.
    // The transport is net.connect's (crate::net_connect): node's address
    // selection, and a failure in node's shape -- `connect ECONNREFUSED
    // 127.0.0.1:8080` with address and port, or the NodeAggregateError of a
    // `localhost` whose every address refused -- which tls.connect emits
    // unchanged.
    let opts = crate::net_connect::ConnectOptions {
        attempt_timeout,
        pin,
        local,
        ..crate::net_connect::ConnectOptions::default()
    };
    let tcp = match crate::net_connect::connect(&host, port, &opts).await {
        Ok(connected) => connected.stream,
        Err(e) => return e.to_outcome(),
    };

    let versions = match protocol_versions(min_version.as_deref(), max_version.as_deref()) {
        Ok(v) => v,
        Err(_) => return no_protocols(),
    };
    let name = server_name.as_deref().unwrap_or(&host);
    let (tls_stream, mut payload, gate) = match client_handshake(
        tcp,
        name,
        ca_pem.as_deref(),
        reject_unauthorized,
        identity.as_deref(),
        check_name,
        &versions,
        &addr,
        alpn,
    )
    .await
    {
        Ok(done) => done,
        Err(outcome) => return outcome,
    };

    let (tcp, _) = tls_stream.get_ref();
    let tcp = tcp.get_ref();
    let local_addr = tcp.local_addr().ok();
    let remote_addr = tcp.peer_addr().ok();

    let handle = ids.fetch_add(1, Ordering::Relaxed);
    let (reader, writer) = tokio::io::split(tls_stream);
    {
        let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
        guard.readers.insert(handle, TlsReader::Client(reader));
        guard.writers.insert(handle, TlsWriter::Client(writer));
        guard.flight_gates.insert(handle, gate);
    }
    payload["handle"] = serde_json::Value::from(handle);
    if let Some(la) = local_addr {
        payload["localAddr"] = crate::tcp::addr_to_json(la);
    }
    if let Some(ra) = remote_addr {
        payload["remoteAddr"] = crate::tcp::addr_to_json(ra);
    }
    OpOutcome::Json(payload.to_string())
}

/// Node's `ERR_SSL_NO_PROTOCOLS_AVAILABLE`, for a version range rustls has
/// nothing to offer in.
fn no_protocols() -> OpOutcome {
    OpOutcome::node_failed(
        "ERR_SSL_NO_PROTOCOLS_AVAILABLE",
        "no protocols available for the requested TLS version range".to_string(),
    )
}

/// The client handshake over any transport, and what a TLSSocket reports of
/// it: `protocol`, `cipher`, `cipherStandardName`, `authorized`,
/// `authorizationError`, `alpnProtocol`, `ephemeralKeyInfo` and the peer
/// chain as `peerCertificates`. `name` is the SNI and the name verified
/// (one trailing dot stripped, as node's `unfqdn` does); `target` names the
/// endpoint in a transport error.
#[allow(clippy::too_many_arguments)]
// clippy::result_large_err (Rust 1.98 and later): boxing the OpOutcome would
// not shrink this Result, whose Ok carries the whole TLS client stream and is larger
// than the error. `allow`, not `expect`: older clippy does not fire here.
#[allow(clippy::result_large_err)]
async fn client_handshake<IO>(
    io: IO,
    name: &str,
    ca_pem: Option<&str>,
    reject_unauthorized: bool,
    identity: Option<&ClientContext>,
    check_name: bool,
    versions: &[&'static rustls::SupportedProtocolVersion],
    target: &str,
    alpn: Vec<Vec<u8>>,
) -> Result<HandshakeDone<IO>, OpOutcome>
where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let sni = unfqdn(name);
    // A name rustls takes as neither a DNS name nor an IP address (`127.1`,
    // `5`, `0x7f.1`, a fullwidth name, `a/b`, `x..y`) does not stop node:
    // OpenSSL sends it as the SNI as it is, and checkServerIdentity judges
    // it (measured on v22.23.5: `127.1` is ERR_TLS_CERT_ALTNAME_INVALID
    // "Host is a non-canonical IP address", a fullwidth `localhost` matches
    // `DNS:localhost`). rustls puts only a valid DNS name in the SNI, so
    // such a handshake runs on a placeholder `ServerName` with no SNI sent,
    // and the verifier checks the name as given (`identity_name`). Up to
    // 0.20 the connect failed before the handshake ("invalid server name").
    let (server_name, identity_name) = match ServerName::try_from(sni.to_string()) {
        Ok(n) => (n, None),
        Err(_) => (
            ServerName::IpAddress(std::net::Ipv4Addr::UNSPECIFIED.into()),
            Some(name.to_string()),
        ),
    };
    let send_sni = identity_name.is_none();

    let gate = Arc::new(flight::FlightGate::default());
    let (mut config, verdict) = match build_client_config(
        ca_pem,
        identity,
        reject_unauthorized,
        check_name,
        identity_name,
        versions,
        gate.clone(),
    ) {
        Ok(built) => built,
        Err(e) => return Err(OpOutcome::Failed(e)),
    };
    config.alpn_protocols = alpn;
    if !send_sni {
        config.enable_sni = false;
    }

    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let io = flight::HeldFlight::new(io, gate.clone());
    let tls_stream = match connector.connect(server_name, io).await {
        Ok(s) => s,
        Err(e) => {
            if reject_unauthorized
                && let Some((failure, peer_chain)) =
                    verdict.lock().unwrap_or_else(|e| e.into_inner()).take()
                && let Some(code) = failure.code
            {
                // A refused name reports the peer certificate as Node's
                // `err.cert` (#198): the chain the verifier held and the
                // store's issuers of it, the same base64 the accepted path
                // sends, for the JS side's `getPeerCertificate(true)`.
                if !peer_chain.is_empty() {
                    let chain: Vec<CertificateDer<'static>> =
                        peer_chain.into_iter().map(CertificateDer::from).collect();
                    let (peer_certificates, store_issuers) =
                        peer_cert_payload(&chain, ca_pem, identity);
                    return Err(OpOutcome::NodeCertRefused {
                        code: code.to_string(),
                        message: failure.message,
                        peer_certificates,
                        store_issuers,
                    });
                }
                return Err(OpOutcome::node_failed(code, failure.message));
            }
            // A fatal alert answering the handshake: Node's code for it
            // (#196). The transport going away instead: Node's disconnect
            // (an EOF), or `read ECONNRESET` (a reset), measured on
            // v22.22.2 against a raw server that closes or resets after
            // the ClientHello.
            if let Some(alert) = received_alert(&e) {
                return Err(alert_outcome(alert));
            }
            match e.kind() {
                std::io::ErrorKind::UnexpectedEof => return Err(disconnected_before_secure()),
                std::io::ErrorKind::ConnectionReset => {
                    return Err(OpOutcome::node_failed_at(
                        "ECONNRESET",
                        "read ECONNRESET".to_string(),
                        "read",
                        None,
                        node_errno("ECONNRESET", &e),
                    ));
                }
                _ => {}
            }
            return Err(tls_fail(e, "connect", target));
        }
    };
    let failure = verdict.lock().unwrap_or_else(|e| e.into_inner()).take();

    let (_, client_conn) = tls_stream.get_ref();
    let protocol = client_conn
        .protocol_version()
        .map(protocol_name)
        .unwrap_or_default();
    let (cipher, cipher_standard_name) = client_conn
        .negotiated_cipher_suite()
        .map(|c| cipher_names(c.suite()))
        .unwrap_or_default();
    let ephemeral_key_info = client_conn
        .negotiated_key_exchange_group()
        .and_then(|g| ephemeral_key_info(g.name()));
    let alpn = client_conn
        .alpn_protocol()
        // One byte per code point, as `parse_alpn_protocols` took the names
        // and as the server side reports its own: a name with a byte above
        // 0x7f comes back equal to the one offered.
        .map(|p| p.iter().map(|&b| char::from(b)).collect::<String>())
        .unwrap_or_default();

    // Node: `authorizationError` is the verify error's code (its message
    // when it has none), null on an accepted certificate.
    let authorization_error = match &failure {
        None => serde_json::Value::Null,
        Some((
            VerifyFailure {
                code: Some(code), ..
            },
            _,
        )) => serde_json::Value::from(*code),
        Some((
            VerifyFailure {
                code: None,
                message,
                ..
            },
            _,
        )) => serde_json::Value::from(message.as_str()),
    };
    let mut payload = serde_json::json!({
        "protocol": protocol,
        "cipher": cipher,
        "cipherStandardName": cipher_standard_name,
        "authorized": failure.is_none(),
        "authorizationError": authorization_error,
        "alpnProtocol": alpn,
    });
    if let Some(info) = ephemeral_key_info {
        payload["ephemeralKeyInfo"] = info;
    }
    // The peer's chain, and -- as Node's getPeerCertificate(true) goes on
    // from the last certificate the peer's chain reaches -- the issuers the
    // context's store holds (GetLastIssuedCert): the `ca` certificates, or
    // the default store, and a pfx's CAs.
    if let Some(chain) = client_conn.peer_certificates() {
        let (peer, issuers) = peer_cert_payload(chain, ca_pem, identity);
        if !peer.is_empty() {
            payload["peerCertificates"] = serde_json::Value::from(peer);
        }
        if !issuers.is_empty() {
            payload["storeIssuers"] = serde_json::Value::from(issuers);
        }
    }
    Ok((tls_stream, payload, gate))
}

/// A finished client handshake: the stream, what the TLSSocket reports of
/// it, and the gate holding its final flight (flight.rs).
type HandshakeDone<IO> = (
    tokio_rustls::client::TlsStream<flight::HeldFlight<IO>>,
    serde_json::Value,
    Arc<flight::FlightGate>,
);

/// `tls.connect({ socket })`: the client handshake over a pipe JS pumps to
/// the socket it already has (crate::byte_pipe), registered under a new
/// handle that tls_read / tls_write / tls_shutdown / tls_close serve as they
/// serve a connection oam opened. Resolves with tls_connect_pinned's payload less
/// the addresses, which are the socket's own (JS has them).
#[allow(clippy::too_many_arguments)]
pub async fn tls_connect_over(
    registry: TlsRegistry,
    pipes: crate::byte_pipe::Pipes,
    ids: Arc<std::sync::atomic::AtomicU64>,
    pipe: u64,
    server_name: String,
    ca_pem: Option<String>,
    reject_unauthorized: bool,
    identity: Option<Arc<ClientContext>>,
    check_name: bool,
    min_version: Option<String>,
    max_version: Option<String>,
    alpn: Vec<Vec<u8>>,
) -> OpOutcome {
    let versions = match protocol_versions(min_version.as_deref(), max_version.as_deref()) {
        Ok(v) => v,
        Err(_) => return no_protocols(),
    };
    let Some(near) = crate::byte_pipe::take_near(&pipes, pipe) else {
        return OpOutcome::Failed(format!("tls: pipe {pipe} is gone"));
    };
    let (tls_stream, mut payload, gate) = match client_handshake(
        near,
        &server_name,
        ca_pem.as_deref(),
        reject_unauthorized,
        identity.as_deref(),
        check_name,
        &versions,
        &server_name,
        alpn,
    )
    .await
    {
        Ok(done) => done,
        Err(outcome) => return outcome,
    };
    let handle = ids.fetch_add(1, Ordering::Relaxed);
    let (reader, writer) = tokio::io::split(tls_stream);
    {
        let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
        guard.readers.insert(handle, TlsReader::Wrapped(reader));
        guard.writers.insert(handle, TlsWriter::Wrapped(writer));
        guard.flight_gates.insert(handle, gate);
    }
    payload["handle"] = serde_json::Value::from(handle);
    OpOutcome::Json(payload.to_string())
}

pub async fn tls_read(registry: TlsRegistry, handle: u64, len: usize) -> OpOutcome {
    let (reader, notify) = {
        let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
        // A read is a use of the connection: the held final flight goes
        // first (flight.rs), drained by this read's own poll of the stream.
        guard.release_flight(handle);
        let Some(reader) = guard.take_reader(handle) else {
            // Closed (or never existed): no cancel Notify for a read that
            // will not park -- one created here outlived the handle (#139).
            return OpOutcome::Failed(format!("tls: read handle {handle} is gone"));
        };
        // Get-or-insert the per-handle cancel Notify (same idiom as
        // tcp_accept) so a concurrent tls_close can wake a parked read.
        let notify = guard
            .cancel
            .entry(handle)
            .or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
            .clone();
        (reader, notify)
    };
    let _in_flight = InFlight {
        registry: registry.clone(),
        handle,
    };

    let buf = vec![0u8; len.clamp(1, 8 * 1024 * 1024)];
    match reader {
        TlsReader::Client(r) => {
            read_half(&registry, handle, r, &notify, buf, TlsReader::Client).await
        }
        TlsReader::Server(r) => {
            read_half(&registry, handle, r, &notify, buf, TlsReader::Server).await
        }
        TlsReader::Wrapped(r) => {
            read_half(&registry, handle, r, &notify, buf, TlsReader::Wrapped).await
        }
    }
}

/// One read on a checked-out half: reinserted (as `back` rebuilds it) after
/// data or EOF, dropped on an error or when tls_close fires the cancel -- a
/// parked read drops its half so the BiLock releases and the stream closes.
async fn read_half<S>(
    registry: &TlsRegistry,
    handle: u64,
    mut r: ReadHalf<S>,
    notify: &tokio::sync::Notify,
    mut buf: Vec<u8>,
    back: fn(ReadHalf<S>) -> TlsReader,
) -> OpOutcome
where
    S: tokio::io::AsyncRead + Unpin,
{
    tokio::select! {
        res = r.read(&mut buf) => match res {
            Ok(0) => {
                reinsert_reader(registry, handle, back(r));
                OpOutcome::Done
            }
            Ok(n) => {
                reinsert_reader(registry, handle, back(r));
                buf.truncate(n);
                OpOutcome::Bytes(buf)
            }
            Err(e) => tls_fail(e, "read", &handle.to_string()),
        },
        // tls_close fired: drop the read half so the BiLock releases and the
        // socket closes; do NOT reinsert.
        _ = notify.notified() => {
            drop(r);
            OpOutcome::Done
        }
    }
}

pub async fn tls_write(registry: TlsRegistry, handle: u64, data: Vec<u8>) -> OpOutcome {
    let writer = {
        let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
        // The held final flight goes ahead of this data (flight.rs).
        guard.release_flight(handle);
        guard.take_writer_cancellable(handle)
    };
    let Some((writer, notify)) = writer else {
        return OpOutcome::Failed(format!("tls: write handle {handle} is gone"));
    };
    let _in_flight = InFlight {
        registry: registry.clone(),
        handle,
    };

    match writer {
        TlsWriter::Client(w) => {
            write_half(&registry, handle, w, &notify, &data, TlsWriter::Client).await
        }
        TlsWriter::Server(w) => {
            write_half(&registry, handle, w, &notify, &data, TlsWriter::Server).await
        }
        TlsWriter::Wrapped(w) => {
            write_half(&registry, handle, w, &notify, &data, TlsWriter::Wrapped).await
        }
    }
}

/// One write on a checked-out half, reinserted (as `back` rebuilds it) once
/// every byte went, dropped on an error or when tls_close fires the cancel.
/// A write the peer is not draining parks here for as long as the peer
/// likes; a close must not wait for it (tcp.rs's write selects against its
/// close wake the same way). What it has not handed the stream yet is
/// dropped, as libuv cancels a write still pending when its handle closes.
async fn write_half<S>(
    registry: &TlsRegistry,
    handle: u64,
    mut w: WriteHalf<S>,
    notify: &tokio::sync::Notify,
    data: &[u8],
    back: fn(WriteHalf<S>) -> TlsWriter,
) -> OpOutcome
where
    S: tokio::io::AsyncWrite + Unpin,
{
    let wrote = tokio::select! {
        biased;
        wrote = w.write_all(data) => wrote,
        // tls_close fired: drop the write half so the BiLock releases and
        // the socket closes; do NOT reinsert.
        _ = notify.notified() => {
            drop(w);
            return OpOutcome::Failed(format!("tls: write handle {handle} is gone"));
        }
    };
    match wrote {
        Ok(()) => {
            reinsert_writer(registry, handle, back(w));
            OpOutcome::Done
        }
        Err(e) => tls_fail(e, "write", &handle.to_string()),
    }
}

/// One close_notify + FIN on a checked-out half, which is dropped either
/// way; tls_close's cancel ends a shutdown parked behind a peer that is not
/// draining.
async fn shutdown_half<S>(mut w: WriteHalf<S>, notify: &tokio::sync::Notify)
where
    S: tokio::io::AsyncWrite + Unpin,
{
    tokio::select! {
        biased;
        _ = w.shutdown() => {}
        _ = notify.notified() => {}
    }
}

pub async fn tls_shutdown(registry: TlsRegistry, handle: u64) -> OpOutcome {
    let writer = {
        let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
        // The held final flight goes ahead of the close_notify (flight.rs).
        guard.release_flight(handle);
        guard.take_writer_cancellable(handle)
    };
    let Some((writer, notify)) = writer else {
        return OpOutcome::Done;
    };
    let _in_flight = InFlight {
        registry: registry.clone(),
        handle,
    };
    match writer {
        TlsWriter::Client(w) => shutdown_half(w, &notify).await,
        TlsWriter::Server(w) => shutdown_half(w, &notify).await,
        TlsWriter::Wrapped(w) => shutdown_half(w, &notify).await,
    }
    OpOutcome::Done
}

pub fn tls_close(registry: &TlsRegistry, handle: u64) {
    let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
    guard.readers.remove(&handle);
    guard.writers.remove(&handle);
    // A flight still held goes with the connection, unsent (flight.rs).
    guard.flight_gates.remove(&handle);
    // Only a half that is out for an await can resurrect the handle; mark
    // the close for it, and let its return clear the mark (#139).
    if guard.in_flight.get(&handle).is_some_and(|n| *n > 0) {
        guard.closed.insert(handle);
    }
    // Wake any parked tls_read so it drops its read half and the socket can
    // close -- otherwise the BiLock keeps the connection (and the event loop)
    // alive and the process hangs at exit.
    if let Some(notify) = guard.cancel.remove(&handle) {
        notify.notify_one();
    }
    // And any parked tls_write / tls_shutdown, which holds the other half.
    // The Notify is dropped from the map either way, so a permit stored for
    // an op that already finished goes with it.
    if let Some(notify) = guard.write_cancel.remove(&handle) {
        notify.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    /// The e2e suite's self-signed CA:TRUE localhost certificate (no
    /// subjectAltName at all, CN=localhost only) -- the shape rustls alone
    /// refuses as a leaf, and the one Node matches by CN. Valid 2025-2125,
    /// as the other fixtures are: the tests that connect with it run on
    /// the real clock.
    const CERT: &str = "-----BEGIN CERTIFICATE-----\n\
MIIDCzCCAfOgAwIBAgIUJscRiMbEzxV45KtAxD+Lly4dJrQwDQYJKoZIhvcNAQEL\n\
BQAwFDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI1MDEwMTAwMDAwMFoYDzIxMjUw\n\
MTAxMDAwMDAwWjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwggEiMA0GCSqGSIb3DQEB\n\
AQUAA4IBDwAwggEKAoIBAQChDlr9+HgndVbQw+meASk37JFR0m2WZjpoGFX/3zjI\n\
QiaeD38wagrRlF0HxhgarHhrArXPzYQLC2aZ1U7/vtYDiro3QIlHOYAXoE31GDOj\n\
IpXbDWW2jA8XIHpKtWpxbUweoD/01f+DD9yS9yNy5rNh4jznuOha6VSZH+JYilI2\n\
4Elzqh0QiR9cb1br8bJnCW61Becpprx4KUuoKb6EOeQ8EfH52gZbF7MVV458UB1A\n\
zzA1dPuaPhA3d+IcUNAcjpSRKdW227uUAAQdj3vyCOdXKLEA9fZ1j2YH8R3hHl5I\n\
6kl5NHttcfr5CZRwMlJoNuUzm8Hd9vfOGK0QYuj8A91BAgMBAAGjUzBRMB0GA1Ud\n\
DgQWBBQ99/D1x3ILUtDY8uvM3shmOSkqYzAfBgNVHSMEGDAWgBQ99/D1x3ILUtDY\n\
8uvM3shmOSkqYzAPBgNVHRMBAf8EBTADAQH/MA0GCSqGSIb3DQEBCwUAA4IBAQAH\n\
jdkIGOWczuu/hZMJ3QZcynx2Uxm7qK3cox56uFpnO7RPkv4jBu9SAOl7WVWwOlYb\n\
MlL7Iamv+A+NdghDucbEiDyw9798hVQggIe1cjMjkdpeXD1vBp2XWzVcFUCkQFjP\n\
kWeSUzzcsaC/rFV5xASqP2RQK+aGAPeUfhgin1lCtuC0zfhfsQVTSD5HrPkTKYMj\n\
7GKUJqmLqTPreCVblP9BCm9S4Og5mvNx1SFwBUIHIcuosk9daaf7JZQynYv1yJRp\n\
E3ybo/8zVvpZ3durGRT9NLilVC289CbYbRWAkh2zmHNA5nZsgxU9/JSLAjgtmLEt\n\
laiOwbm2oOPQ9QfligDD\n\
-----END CERTIFICATE-----";

    const KEY: &str = "-----BEGIN PRIVATE KEY-----\n\
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQChDlr9+HgndVbQ\n\
w+meASk37JFR0m2WZjpoGFX/3zjIQiaeD38wagrRlF0HxhgarHhrArXPzYQLC2aZ\n\
1U7/vtYDiro3QIlHOYAXoE31GDOjIpXbDWW2jA8XIHpKtWpxbUweoD/01f+DD9yS\n\
9yNy5rNh4jznuOha6VSZH+JYilI24Elzqh0QiR9cb1br8bJnCW61Becpprx4KUuo\n\
Kb6EOeQ8EfH52gZbF7MVV458UB1AzzA1dPuaPhA3d+IcUNAcjpSRKdW227uUAAQd\n\
j3vyCOdXKLEA9fZ1j2YH8R3hHl5I6kl5NHttcfr5CZRwMlJoNuUzm8Hd9vfOGK0Q\n\
Yuj8A91BAgMBAAECgf9+I0AgqPlx7fSQjN/rX/1oT1+BNc2efXJBFM5GGA3gye50\n\
3K5AvMy8V/aEoCFAwtOM/BJpLgy8mbFByk6U/mGfZIdzvpfFsMMhvetQiiPnIK89\n\
YMDIt+kZs9YTrQIw0+lKEzgECZaUj1exwt2AoC7d+tK4qZlRmm0ngFFGBw9c6g4E\n\
bKpZPPb62HjVAPcPPNJzj0ULTCkFQ7CPhgyz7q6UQUQJ0kM/8DWbnI9qbOWkv0qN\n\
TafdX50piyHstcXGNFelOXmUMw1qQvbPo28qpzkxH7bDU8pShzsnySJL2HL5Wxbr\n\
PbzZ94WOOLXfD3OmT5oW9kHDpH/zUd8pKlbYkNkCgYEA1ygCE4ZSNm0B7U8iwgBK\n\
0Aszxpnf9f4aKKfb9CsmLaf4rxmAAqRaxT4Eki2yebqRX15Ctzlf1ryddKxNAAdh\n\
gCcc+KAdwoJOO3pkwac+r/jsmvWqXHHi/Jn9Bhj886n5NkDGfKiCBL3rUHonwOjN\n\
7y61ExJIy46kOM81Pm88B90CgYEAv6E6owvvAjFs1eoWD5oyUnO1HeAhKvBClDjZ\n\
dcoY965ak5RFM4Da/HcnXAho4+pJY+4O48PIi8nQeZugm8DvpOKfivxYTI3ISDmz\n\
CG0m7N9jJiYOPyt8dpn7Yl7R8OqFvfZAd/KkJ1wBMpsKy1MGU1pdny9mVaAVjxei\n\
fnxNprUCgYEAn2onT6wgUe8mlFwkFrX8uHT0Ydw1EqC5ZRIqaJln6kAghCxSqqJ4\n\
FtjCrkRpjsPrXkwLBpLeLc8GoyHe03ykgz13u8d3BV1i9bLT4KA4VE4NkSsglOpV\n\
EnBOByyQj0GLQuVvq4F3BGhrZ+96cPaNTwC+bWkIwrnnd6gffSkRw4kCgYEAsAEE\n\
mzZdunTs0nii9IeaipJNmnf93rM3Y23nhUEut2ZDOOLowEosV8+UrfnnZNYNvCOt\n\
N1LeAk5FFTx0QjntoVKoWH43F3DtsDCWmDmwk8UFCsfPNAPb2A7LjekrCAxO9E+V\n\
nNWWIbRmQTWXr3G9EJeh/5AIfMKAqqF5lJTUuTUCgYEAtzMfzgUekShhJoGov7uH\n\
MyykhATJv+3ZlR0BCuEjgb7Lu6tu/pbgD1SkhpQ3QbM+XF5DgNJWxQATcgPWP6wy\n\
C7rRXUYQtUTmtwTetACx3EEz7k2ixAxxdDCUPJIxGcVIPVKt6sTovr3yGLMuc4f7\n\
I5PYIZ3kyY8EsQqX4JpTtbY=\n\
-----END PRIVATE KEY-----";

    fn identity(alt_names: Option<&str>, cn: &[&str]) -> CertIdentity {
        CertIdentity::from_node_shape(alt_names, cn.iter().map(|s| s.to_string()).collect())
    }

    /// Every row was run through node v22.23.5's `tls.checkServerIdentity`
    /// with the same inputs; `None` is a match, `Some` its `reason`. The
    /// first 30 answer the same on v22.22.2; the last 10 are v22.23.5's
    /// host normalization and non-canonical-IP refusal, where v22.22.2
    /// matched the raw host (`5` against `DNS:5` matched).
    #[test]
    fn check_identity_matches_node_row_for_row() {
        let both = Some("DNS:localhost, IP Address:127.0.0.1");
        let rows: [(&str, CertIdentity, Option<&str>); 40] = [
            ("localhost", identity(both, &[]), None),
            ("LOCALHOST", identity(both, &[]), None),
            ("localhost", identity(Some("DNS:LOCALHOST"), &[]), None),
            ("localhost.", identity(Some("DNS:localhost"), &[]), None),
            ("localhost", identity(Some("DNS:localhost."), &[]), None),
            (
                "example.com",
                identity(both, &[]),
                Some(
                    "Host: example.com. is not in the cert's altnames: DNS:localhost, IP Address:127.0.0.1",
                ),
            ),
            ("127.0.0.1", identity(both, &[]), None),
            (
                "127.0.0.1",
                identity(Some("DNS:otherhost.example"), &[]),
                Some("IP: 127.0.0.1 is not in the cert's list: "),
            ),
            (
                "::1",
                identity(Some("DNS:localhost, IP Address:0:0:0:0:0:0:0:1"), &[]),
                None,
            ),
            (
                "0:0:0:0:0:0:0:1",
                identity(Some("IP Address:0:0:0:0:0:0:0:1"), &[]),
                None,
            ),
            (
                "10.0.0.1",
                identity(
                    Some("IP Address:127.0.0.1, IP Address:0:0:0:0:0:0:0:1"),
                    &[],
                ),
                Some("IP: 10.0.0.1 is not in the cert's list: 127.0.0.1, ::1"),
            ),
            ("localhost", identity(None, &["localhost"]), None),
            ("LocalHost", identity(None, &["localhost"]), None),
            (
                "example.com",
                identity(None, &["localhost"]),
                Some("Host: example.com. is not cert's CN: localhost"),
            ),
            (
                "example.com",
                identity(None, &["a", "b"]),
                Some("Host: example.com. is not cert's CN: a,b"),
            ),
            (
                "localhost",
                identity(Some("IP Address:127.0.0.1"), &["localhost"]),
                None,
            ),
            (
                "localhost",
                identity(None, &[]),
                Some("Cert does not contain a DNS name"),
            ),
            (
                "127.0.0.1",
                identity(None, &["127.0.0.1"]),
                Some("IP: 127.0.0.1 is not in the cert's list: "),
            ),
            (
                "a.example.test",
                identity(Some("DNS:*.example.test"), &[]),
                None,
            ),
            (
                "b.a.example.test",
                identity(Some("DNS:*.example.test"), &[]),
                Some("Host: b.a.example.test. is not in the cert's altnames: DNS:*.example.test"),
            ),
            (
                "a.test",
                identity(Some("DNS:*.test"), &[]),
                Some("Host: a.test. is not in the cert's altnames: DNS:*.test"),
            ),
            (
                "xa.example.test",
                identity(Some("DNS:x*.example.test"), &[]),
                None,
            ),
            (
                "axb.example.test",
                identity(Some("DNS:a*b.example.test"), &[]),
                None,
            ),
            (
                "a.example.test",
                identity(Some("DNS:a*b.example.test"), &[]),
                Some("Host: a.example.test. is not in the cert's altnames: DNS:a*b.example.test"),
            ),
            (
                "xn--a.example.test",
                identity(Some("DNS:xn--*.example.test"), &[]),
                Some(
                    "Host: xn--a.example.test. is not in the cert's altnames: DNS:xn--*.example.test",
                ),
            ),
            (
                "b.example.test",
                identity(
                    Some(
                        "DNS:a.example.test, email:x@y, URI:http://example.com, DNS:b.example.test",
                    ),
                    &[],
                ),
                None,
            ),
            ("other", identity(Some("email:x@y"), &["other"]), None),
            (
                "",
                identity(Some("DNS:localhost"), &[]),
                Some("Host: . is not in the cert's altnames: DNS:localhost"),
            ),
            ("A.b.c", identity(Some("DNS:*.b.c"), &[]), None),
            (
                "\u{e9}.example.test",
                identity(Some("DNS:\u{e9}.example.test"), &[]),
                Some(
                    "Host: \u{e9}.example.test. is not in the cert's altnames: DNS:\u{e9}.example.test",
                ),
            ),
            (
                "\u{e9}.example.test",
                identity(Some("DNS:xn--9ca.example.test"), &[]),
                None,
            ),
            (
                "5",
                identity(Some("DNS:5"), &[]),
                Some("Host is a non-canonical IP address"),
            ),
            (
                "127.1",
                identity(both, &[]),
                Some("Host is a non-canonical IP address"),
            ),
            (
                "0x7f.0x0.0x0.0x1",
                identity(Some("DNS:0x7f.0x0.0x0.0x1"), &[]),
                Some("Host is a non-canonical IP address"),
            ),
            (
                "5.",
                identity(Some("IP Address:0.0.0.5"), &[]),
                Some("Host is a non-canonical IP address"),
            ),
            (
                "a.0x1",
                identity(Some("DNS:a.0x1"), &[]),
                Some("Host: a.0x1. is not in the cert's altnames: DNS:a.0x1"),
            ),
            ("a%2eb.test", identity(Some("DNS:a.b.test"), &[]), None),
            (
                "::1",
                identity(Some("IP Address:0:0:0:0:0:0:0:1"), &[]),
                None,
            ),
            ("0.0.0.5", identity(Some("IP Address:0.0.0.5"), &[]), None),
            ("a_b.test", identity(Some("DNS:a_b.test"), &[]), None),
        ];
        for (host, identity, expected) in rows {
            assert_eq!(
                check_identity(host, &identity).as_deref(),
                expected,
                "host {host:?} against {identity:?}"
            );
        }
    }

    /// The e2e certificate carries no subjectAltName at all (CN=localhost
    /// only), so Node matches it by CN -- the fallback webpki lacks.
    #[test]
    fn identity_is_read_off_the_certificate_in_openssl_spelling() {
        let der = CertificateDer::from_pem_slice(CERT.as_bytes()).unwrap();
        let identity = CertIdentity::from_der(der.as_ref());
        assert_eq!(identity.alt_names, None);
        assert!(identity.dns_names.is_empty());
        assert!(identity.ips.is_empty());
        assert_eq!(identity.cn, Some(vec!["localhost".to_string()]));
        assert_eq!(check_identity("localhost", &identity), None);
        assert_eq!(
            check_identity("example.com", &identity).as_deref(),
            Some("Host: example.com. is not cert's CN: localhost")
        );
        assert_eq!(
            check_identity("127.0.0.1", &identity).as_deref(),
            Some("IP: 127.0.0.1 is not in the cert's list: ")
        );
    }

    #[test]
    fn unknown_issuer_is_named_from_the_chain_shape() {
        let cert = CertificateDer::from_pem_slice(CERT.as_bytes()).unwrap();
        // A self-signed leaf alone, and the same leaf echoed as its own
        // chain (OpenSSL de-duplicates): depth zero both times.
        assert_eq!(
            classify_unknown_issuer(&cert, &[], &[]).code,
            Some("DEPTH_ZERO_SELF_SIGNED_CERT")
        );
        assert_eq!(
            classify_unknown_issuer(&cert, std::slice::from_ref(&cert), &[]).code,
            Some("DEPTH_ZERO_SELF_SIGNED_CERT")
        );
        assert_eq!(
            classify_unknown_issuer(&cert, &[], &[]).message,
            format!("self-signed certificate{SYSTEM_CA_HINT}")
        );
    }

    /// A platform verifier that refuses a chain in its own words still gets
    /// Node's name. Apple's Security framework maps only
    /// `errSecCreateChainFailed` to `UnknownIssuer` and returns every other
    /// refusal as an opaque `Other(<OSStatus>)`; matching on `UnknownIssuer`
    /// alone left those unnamed, and the transport reported a refused
    /// certificate as `ECONNRESET` `socket hang up` on macOS.
    #[test]
    fn an_opaque_platform_refusal_is_still_named_from_the_chain() {
        let cert = CertificateDer::from_pem_slice(CERT.as_bytes()).unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let now = UnixTime::since_unix_epoch(std::time::Duration::from_secs(1_789_000_000));
        let opaque = rustls::Error::InvalidCertificate(CertificateError::Other(
            rustls::OtherError(Arc::from(Box::<dyn std::error::Error + Send + Sync>::from(
                "Certificate 0 \"localhost\" has errors: not trusted: -67843",
            ))),
        ));
        let named = refusal_in_node_terms(&cert, &[], &name, now, &opaque)
            .expect("an opaque certificate refusal is still read off the chain");
        assert_eq!(named.code, Some("DEPTH_ZERO_SELF_SIGNED_CERT"));
        assert_eq!(
            named.message,
            format!("self-signed certificate{SYSTEM_CA_HINT}")
        );

        // A refusal that is not about the certificate keeps its own error.
        assert!(
            refusal_in_node_terms(&cert, &[], &name, now, &rustls::Error::DecryptError,).is_none(),
            "only a certificate refusal is renamed"
        );
    }

    /// A self-signed development certificate (P-256, CA:FALSE, key usage
    /// digitalSignature only, extended key usage serverAuth, SAN
    /// DNS:localhost and IP:127.0.0.1, valid 2025-2125), a leaf for
    /// api.example.com signed with its key, and a self-signed certificate
    /// whose extended key usage is clientAuth only. node v22.22.2, with the
    /// first in NODE_EXTRA_CA_CERTS, accepts it served as its own
    /// certificate and refuses the second; with the third, refuses it served
    /// as itself with `INVALID_PURPOSE`; with the second alone, refuses it
    /// with `UNABLE_TO_VERIFY_LEAF_SIGNATURE` (all measured).
    const DEV_CERT: &str = "-----BEGIN CERTIFICATE-----\n\
MIIBrDCCAVKgAwIBAgIUOhmQZYt9Bjx2GmWM6t1lMYG6XnAwCgYIKoZIzj0EAwIw\n\
HDEaMBgGA1UEAwwRb2FtIGRldiBsb2NhbGhvc3QwIBcNMjUwMTAxMDAwMDAwWhgP\n\
MjEyNTAxMDEwMDAwMDBaMBwxGjAYBgNVBAMMEW9hbSBkZXYgbG9jYWxob3N0MFkw\n\
EwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE5yzAM4KyR4WAoPnqlA5I4956IqSIK5C0\n\
qhDvJoTws1BXnIFCGySUiKt+ym7O0AjL2X6K4479ohfwYX0GsA0N0KNwMG4wGgYD\n\
VR0RBBMwEYIJbG9jYWxob3N0hwR/AAABMAwGA1UdEwEB/wQCMAAwDgYDVR0PAQH/\n\
BAQDAgeAMBMGA1UdJQQMMAoGCCsGAQUFBwMBMB0GA1UdDgQWBBRZIWZkadOURbzJ\n\
hPc9wc1ty+lu1jAKBggqhkjOPQQDAgNIADBFAiB0kOXBGX8XphkW2VSsP9xRR5eF\n\
Io8nesrXS7xDFFyo+wIhAJQ+G5IO6arB0XGOI1gRmTKcVtl9bwv8lpza3cr/lKR1\n\
-----END CERTIFICATE-----\n";

    const MINTED_BY_DEV_CERT: &str = "-----BEGIN CERTIFICATE-----\n\
MIIBpjCCAUugAwIBAgIBAjAKBggqhkjOPQQDAjAcMRowGAYDVQQDDBFvYW0gZGV2\n\
IGxvY2FsaG9zdDAgFw0yNTAxMDEwMDAwMDBaGA8yMTI1MDEwMTAwMDAwMFowGjEY\n\
MBYGA1UEAwwPYXBpLmV4YW1wbGUuY29tMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcD\n\
QgAEN6fQkfE1EZKW+OcZIEFixB2kF/tvaaJdQ1bgEoLRj+4GHAWfqoCuTHIpxqS8\n\
2HKoRgnO5iP6ysRmpGposTw9m6N+MHwwGgYDVR0RBBMwEYIPYXBpLmV4YW1wbGUu\n\
Y29tMAkGA1UdEwQCMAAwEwYDVR0lBAwwCgYIKwYBBQUHAwEwHQYDVR0OBBYEFBsK\n\
Y54HVtaPXg7CRiDV3gV8/nHuMB8GA1UdIwQYMBaAFFkhZmRp05RFvMmE9z3BzW3L\n\
6W7WMAoGCCqGSM49BAMCA0kAMEYCIQDiF33CY6Hy4OF+1HzWd7NkQPUoO1ItP3EO\n\
dXwNhtk1PgIhANPMCIJpgEhY29bZrgejraEMOHIbetKCQzq/eknK2H++\n\
-----END CERTIFICATE-----\n";

    const CLIENT_ONLY_CERT: &str = "-----BEGIN CERTIFICATE-----\n\
MIIBjTCCATKgAwIBAgIUKGSj6ZQ9JVKut7sib9f+UEE4IggwCgYIKoZIzj0EAwIw\n\
FDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI1MDEwMTAwMDAwMFoYDzIxMjUwMTAx\n\
MDAwMDAwWjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwWTATBgcqhkjOPQIBBggqhkjO\n\
PQMBBwNCAAQHbBVWlR6yKfddR38qJxLUolWId+i7vFSYemj8yQJpBExtHtWErwCd\n\
wKqOiOiKegpftLhoa1U+WbZ6WvgfJ+Lao2AwXjAaBgNVHREEEzARgglsb2NhbGhv\n\
c3SHBH8AAAEwDAYDVR0TAQH/BAIwADATBgNVHSUEDDAKBggrBgEFBQcDAjAdBgNV\n\
HQ4EFgQUHxxo6zKn2lMRIoV38oL4T+oFeYMwCgYIKoZIzj0EAwIDSQAwRgIhANMg\n\
gPgvbHGQaCm12cfNKnd/xmUTkF82n0T9GLV5yq7VAiEAwtlptz96LHw0VD7qdIV1\n\
v9rosiSQqKE13Nl/HtOJB/w=\n\
-----END CERTIFICATE-----\n";

    fn pem_der(pem: &str) -> CertificateDer<'static> {
        CertificateDer::from_pem_slice(pem.as_bytes()).unwrap()
    }

    /// Node's verdict on a chain through the bundle: its self-signed
    /// certificate served as the leaf is trusted by name, then refused on the
    /// host name or on its validity period; a chain nothing in the bundle
    /// anchors is not this verifier's to judge.
    #[test]
    fn the_extra_ca_verifier_judges_what_the_bundle_anchors() {
        let cert = pem_der(CERT);
        let verifier = ExtraCaVerifier::new(std::slice::from_ref(&cert))
            .expect("a bundle with a self-signed certificate has a verifier");
        let now = UnixTime::since_unix_epoch(std::time::Duration::from_secs(1_789_000_000));
        let localhost = ServerName::try_from("localhost").unwrap();
        assert!(matches!(
            verifier.judge(&cert, &[], &localhost, now),
            ExtraCaVerdict::Accepted
        ));
        let elsewhere = ServerName::try_from("example.com").unwrap();
        match verifier.judge(&cert, &[], &elsewhere, now) {
            ExtraCaVerdict::Refused(failure) => {
                assert_eq!(failure.code, Some("ERR_TLS_CERT_ALTNAME_INVALID"));
            }
            other => panic!("{other:?}"),
        }
        // Past the fixture's notAfter (2125-01-01, 4_891_363_200).
        let later = UnixTime::since_unix_epoch(std::time::Duration::from_secs(5_000_000_000));
        match verifier.judge(&cert, &[], &localhost, later) {
            ExtraCaVerdict::Refused(failure) => {
                assert_eq!(failure.code, Some("CERT_HAS_EXPIRED"));
            }
            other => panic!("{other:?}"),
        }
        // A server leaf from an issuer the bundle does not hold.
        assert!(matches!(
            verifier.judge(
                &pem_der(MINTED_BY_DEV_CERT),
                &[],
                &ServerName::try_from("api.example.com").unwrap(),
                now
            ),
            ExtraCaVerdict::NotAnchored
        ));
        // A bundle with nothing self-signed has no verifier at all.
        assert!(ExtraCaVerifier::new(&[pem_der(MINTED_BY_DEV_CERT)]).is_none());
        assert!(ExtraCaVerifier::new(&[]).is_none());
    }

    /// A self-signed server certificate in the bundle is trusted as itself
    /// but cannot issue: node refuses a leaf signed with its key, so the
    /// verifier does not anchor one.
    #[test]
    fn a_self_signed_server_certificate_in_the_bundle_cannot_issue() {
        let dev = pem_der(DEV_CERT);
        assert!(!can_anchor(dev.as_ref()), "CA:FALSE, no keyCertSign");
        assert!(can_anchor(pem_der(CERT).as_ref()), "CA:TRUE, no key usage");
        let verifier = ExtraCaVerifier::new(std::slice::from_ref(&dev)).unwrap();
        let now = UnixTime::since_unix_epoch(std::time::Duration::from_secs(1_800_000_000));
        assert!(matches!(
            verifier.judge(&dev, &[], &ServerName::try_from("localhost").unwrap(), now),
            ExtraCaVerdict::Accepted
        ));
        assert!(matches!(
            verifier.judge(
                &pem_der(MINTED_BY_DEV_CERT),
                &[],
                &ServerName::try_from("api.example.com").unwrap(),
                now
            ),
            ExtraCaVerdict::NotAnchored
        ));
    }

    /// OpenSSL's SSL-server purpose check on the leaf: node refuses a
    /// clientAuth-only certificate even when the bundle trusts it by name.
    #[test]
    fn a_leaf_that_is_not_for_a_server_is_refused_as_node_refuses_it() {
        assert!(
            serves_tls(pem_der(DEV_CERT).as_ref()),
            "serverAuth, digitalSignature"
        );
        assert!(
            serves_tls(pem_der(CERT).as_ref()),
            "no key usage of either kind"
        );
        assert!(
            !serves_tls(pem_der(CLIENT_ONLY_CERT).as_ref()),
            "clientAuth only"
        );
        let client_only = pem_der(CLIENT_ONLY_CERT);
        let verifier = ExtraCaVerifier::new(std::slice::from_ref(&client_only)).unwrap();
        let now = UnixTime::since_unix_epoch(std::time::Duration::from_secs(1_800_000_000));
        match verifier.judge(
            &client_only,
            &[],
            &ServerName::try_from("localhost").unwrap(),
            now,
        ) {
            ExtraCaVerdict::Refused(failure) => {
                assert_eq!(failure.code, Some("INVALID_PURPOSE"));
                assert_eq!(failure.message, "unsuitable certificate purpose");
            }
            other => panic!("{other:?}"),
        }
        // tls.connect's verifier takes the same verdict on a leaf it trusts
        // by name (`ca: CLIENT_ONLY_CERT`, served as itself): the purpose
        // check runs before the trusted-leaf shortcut, not only on the
        // fetch path's second verdict.
        match verifier.inner.verdict(
            &client_only,
            &[],
            &ServerName::try_from("localhost").unwrap(),
            now,
        ) {
            Err((failure, error)) => {
                assert_eq!(failure.code, Some("INVALID_PURPOSE"));
                assert!(matches!(
                    error,
                    rustls::Error::InvalidCertificate(CertificateError::InvalidPurpose)
                ));
            }
            Ok(()) => panic!("a clientAuth-only leaf trusted by name was accepted"),
        }
    }

    /// A private root whose extended key usage is clientAuth only (CA:TRUE,
    /// keyCertSign, valid 2025-2125), and a plain one: node refuses a server
    /// chain under the first with `INVALID_PURPOSE` and accepts one under the
    /// second (measured on v22.22.2).
    const CLIENT_AUTH_ROOT: &str = "-----BEGIN CERTIFICATE-----\n\
MIIBfTCCASOgAwIBAgIUI1098FdYdTj8X8B+xuEboLHgK9owCgYIKoZIzj0EAwIw\n\
ETEPMA0GA1UEAwwGb2FtIHIxMCAXDTI1MDEwMTAwMDAwMFoYDzIxMjUwMTAxMDAw\n\
MDAwWjARMQ8wDQYDVQQDDAZvYW0gcjEwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNC\n\
AATXzpcevkp9Ow2xyEk43xmfEmim6ZQwplcqdbxCrmjF0ysNMNPOjqyEmrnhbO2v\n\
LZJJ49Pj6YJYaLxRJBrX7WgIo1cwVTAPBgNVHRMBAf8EBTADAQH/MA4GA1UdDwEB\n\
/wQEAwIBBjATBgNVHSUEDDAKBggrBgEFBQcDAjAdBgNVHQ4EFgQU1524FNJeMtZS\n\
km45UYo35cF2UTMwCgYIKoZIzj0EAwIDSAAwRQIhAI9rPQeY7hNMnEXgoxupyjxz\n\
a7PkPJrihqFWD0EwOZLLAiAtU7dwEVX+FsEgS3OiyRVE1+spv6uMTEFSdHlngxMb\n\
sg==\n\
-----END CERTIFICATE-----\n";

    const PLAIN_ROOT: &str = "-----BEGIN CERTIFICATE-----\n\
MIIBaDCCAQ6gAwIBAgIUVXdVR3izTncWb8neZh9ZBDniTukwCgYIKoZIzj0EAwIw\n\
ETEPMA0GA1UEAwwGb2FtIHI1MCAXDTI1MDEwMTAwMDAwMFoYDzIxMjUwMTAxMDAw\n\
MDAwWjARMQ8wDQYDVQQDDAZvYW0gcjUwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNC\n\
AASr8X8TMwnXsBC5T5AKMhYME1INjigI1zSA8/XxThE7yggZqrFeiU+tr1eguqNS\n\
aKm0rPPl7cN0oLd1tXQpzK4vo0IwQDAPBgNVHRMBAf8EBTADAQH/MA4GA1UdDwEB\n\
/wQEAwIBBjAdBgNVHQ4EFgQUdALZg6FgwMjhj1v1A1xQSO+D0e8wCgYIKoZIzj0E\n\
AwIDSAAwRQIhAP16CfYP6llNefP53Ez0EP5VPEfQIfhl+qveYhaFPbnQAiATrEZp\n\
RPKrIMIQSTEunGHpHfEW3H/9HD37A0UYrchbGA==\n\
-----END CERTIFICATE-----\n";

    /// A root anchors a TLS server chain only if its extended key usage
    /// allows a server: OpenSSL checks the trust anchor's as it checks every
    /// certificate's in the chain.
    #[test]
    fn a_root_whose_extended_key_usage_excludes_servers_anchors_nothing() {
        assert!(can_anchor(pem_der(PLAIN_ROOT).as_ref()));
        assert!(!can_anchor(pem_der(CLIENT_AUTH_ROOT).as_ref()));
        // Trusted by name all the same, as any self-signed bundle
        // certificate is: the verifier exists, and anchors nothing.
        assert!(ExtraCaVerifier::new(&[pem_der(CLIENT_AUTH_ROOT)]).is_some());
    }

    /// The `ca` option's certificates anchor a chain on the same rules: a
    /// self-signed one OpenSSL does not take as a CA for the purpose stays
    /// out of the root store, and a chain that ends at it carries node's
    /// name for the refusal. The purpose decides which extended key usage
    /// passes.
    #[test]
    fn a_ca_certificate_that_is_no_ca_anchors_nothing_and_names_the_refusal() {
        let refusal = |pem: &str, purpose| {
            anchor_refusal(pem_der(pem).as_ref(), purpose).map(|f| (f.code, f.message))
        };
        assert_eq!(refusal(PLAIN_ROOT, ChainPurpose::Server), None);
        assert_eq!(refusal(PLAIN_ROOT, ChainPurpose::Client), None);
        assert_eq!(
            refusal(CLIENT_AUTH_ROOT, ChainPurpose::Server),
            Some((
                Some("INVALID_PURPOSE"),
                "unsuitable certificate purpose".to_string()
            ))
        );
        assert_eq!(refusal(CLIENT_AUTH_ROOT, ChainPurpose::Client), None);
        let no_cert_sign = Some((
            Some("UNSPECIFIED"),
            "key usage does not include certificate signing".to_string(),
        ));
        assert_eq!(refusal(DEV_CERT, ChainPurpose::Server), no_cert_sign);

        let mut root_store = rustls::RootCertStore::empty();
        let mut refused = Vec::new();
        for pem in [PLAIN_ROOT, DEV_CERT, MINTED_BY_DEV_CERT] {
            add_user_anchor(
                &mut root_store,
                &mut refused,
                &pem_der(pem),
                ChainPurpose::Server,
            );
        }
        assert_eq!(root_store.len(), 1, "the plain root alone anchors");
        assert_eq!(
            refused.len(),
            1,
            "the one that is not self-signed is neither"
        );
        assert_eq!(refused[0].0, pem_der(DEV_CERT));
        // A leaf its key signed is refused under its name; a chain that
        // ends elsewhere is left to `classify_unknown_issuer`.
        assert_eq!(
            refused_anchor_failure(&pem_der(MINTED_BY_DEV_CERT), &[], &refused)
                .map(|f| (f.code, f.message)),
            no_cert_sign
        );
        assert_eq!(refused_anchor_failure(&pem_der(CERT), &[], &refused), None);
    }

    /// A `ca` with a section that will not decode is read as the server
    /// side reads it: what parses is kept, the rest ignored, and the
    /// connection is not failed for it.
    #[test]
    fn a_ca_with_an_undecodable_section_still_builds_a_client() {
        let ca = format!(
            "-----BEGIN CERTIFICATE-----\n!!!! not base64 !!!!\n-----END CERTIFICATE-----\n{CERT}"
        );
        assert_eq!(server::ca_certificates(std::slice::from_ref(&ca)).len(), 1);
        let versions = protocol_versions(None, None).unwrap();
        assert!(
            build_client_config(Some(&ca), None, true, true, None, &versions, Arc::default())
                .is_ok()
        );
        let garbage = "not a certificate at all";
        assert!(
            build_client_config(
                Some(garbage),
                None,
                true,
                true,
                None,
                &versions,
                Arc::default()
            )
            .is_ok()
        );
    }

    #[test]
    fn extra_ca_bundle_loads_up_to_the_first_bad_section() {
        let bad = "-----BEGIN CERTIFICATE-----\nnot base64 !!!\n-----END CERTIFICATE-----\n";
        let (certs, error) = pem_certs_until_error(format!("{CERT}\n{bad}").as_bytes());
        assert_eq!(certs.len(), 1);
        assert_eq!(
            error.as_deref(),
            Some("error:04800064:PEM routines::bad base64 decode")
        );
        let (certs, error) = pem_certs_until_error(format!("{bad}{CERT}").as_bytes());
        assert!(certs.is_empty());
        assert!(error.is_some());
        // No certificate at all is not an error (OpenSSL's end-of-file).
        assert_eq!(
            pem_certs_until_error(b"just some text, no certificates\n"),
            (Vec::new(), None)
        );
        assert_eq!(pem_certs_until_error(b""), (Vec::new(), None));
        // A key in the bundle is skipped, as PEM_read_bio_X509 skips it.
        let (certs, error) = pem_certs_until_error(format!("{KEY}\n{CERT}").as_bytes());
        assert_eq!((certs.len(), error), (1, None));
    }

    #[test]
    fn extra_ca_file_warnings_are_node_s_lines() {
        let dir = std::env::temp_dir().join(format!("oam-extra-ca-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("does-not-exist.pem");
        let loaded = load_extra_ca_file(missing.as_os_str());
        assert!(loaded.certs.is_empty());
        assert_eq!(
            loaded.warning.as_deref(),
            Some(
                format!(
                    "Warning: Ignoring extra certs from `{}`, load failed: error:80000002:system library::No such file or directory",
                    missing.display()
                )
                .as_str()
            )
        );
        let good = dir.join("ca.pem");
        std::fs::write(&good, CERT).unwrap();
        let loaded = load_extra_ca_file(good.as_os_str());
        assert_eq!((loaded.certs.len(), loaded.warning), (1, None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn openssl_system_error_is_hex_code_plus_strerror() {
        let enoent = std::io::Error::from_raw_os_error(2);
        assert_eq!(
            openssl_system_error(&enoent),
            "error:80000002:system library::No such file or directory"
        );
        let e13 = std::io::Error::from_raw_os_error(13);
        assert_eq!(
            openssl_system_error(&e13),
            "error:8000000D:system library::Permission denied"
        );
    }

    /// The `ProtocolVersion`s of a `protocol_versions` result, high-to-low, so
    /// a test can name the selected set without pointer comparisons.
    fn selected(
        min: Option<&str>,
        max: Option<&str>,
    ) -> Result<Vec<rustls::ProtocolVersion>, String> {
        protocol_versions(min, max).map(|v| v.iter().map(|p| p.version).collect())
    }

    /// The provider is ring's whole suite set in Node's preference order:
    /// `tls.DEFAULT_CIPHERS` as `openssl ciphers -v` expands it, narrowed to
    /// what rustls implements (v22.22.2 / OpenSSL 3.5). The order decides
    /// what `getCipher()` reports on a pinned 1.2 handshake between two oam
    /// peers: rustls's own order put AES-256 first, Node's puts AES-128
    /// first, and a client offering rustls's order against a server picking
    /// by Node's (conformance case 178) would show the difference.
    #[test]
    fn node_crypto_provider_orders_ring_suites_as_node_does() {
        use rustls::CipherSuite as C;
        let provider = node_crypto_provider();
        let ids: Vec<C> = provider.cipher_suites.iter().map(|s| s.suite()).collect();
        assert_eq!(
            ids,
            vec![
                C::TLS13_AES_256_GCM_SHA384,
                C::TLS13_CHACHA20_POLY1305_SHA256,
                C::TLS13_AES_128_GCM_SHA256,
                C::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
                C::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
                C::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
                C::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
                C::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
                C::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
            ]
        );
        // Nothing ring offers is dropped, and nothing is listed twice: the
        // same set, only reordered.
        let mut ring: Vec<u16> = rustls::crypto::ring::ALL_CIPHER_SUITES
            .iter()
            .map(|s| u16::from(s.suite()))
            .collect();
        let mut ours: Vec<u16> = ids.iter().map(|c| u16::from(*c)).collect();
        ring.sort_unstable();
        ours.sort_unstable();
        assert_eq!(ours, ring);
        // The key exchange groups are Node v26's default pair first -- the
        // X25519MLKEM768 hybrid, then X25519 -- then ring's others, in ring's
        // order; signature algorithms are ring's own.
        let ring_default = rustls::crypto::ring::default_provider();
        let groups = |p: &rustls::crypto::CryptoProvider| {
            p.kx_groups.iter().map(|g| g.name()).collect::<Vec<_>>()
        };
        assert_eq!(
            groups(&provider),
            vec![
                rustls::NamedGroup::X25519MLKEM768,
                rustls::NamedGroup::X25519,
                rustls::NamedGroup::secp256r1,
                rustls::NamedGroup::secp384r1,
            ]
        );
        assert_eq!(groups(&provider)[1..], groups(&ring_default)[..]);
        // The one handed out by reference and the one built by value agree.
        let by_value: Vec<C> = node_crypto_provider_value()
            .cipher_suites
            .iter()
            .map(|s| s.suite())
            .collect();
        assert_eq!(by_value, ids);
    }

    #[test]
    fn tls_version_rank_maps_only_nodes_four_names() {
        assert_eq!(tls_version_rank("TLSv1"), Some(1));
        assert_eq!(tls_version_rank("TLSv1.1"), Some(2));
        assert_eq!(tls_version_rank("TLSv1.2"), Some(3));
        assert_eq!(tls_version_rank("TLSv1.3"), Some(4));
        assert_eq!(tls_version_rank("TLSv1.4"), None);
        assert_eq!(tls_version_rank("SSLv3"), None);
        assert_eq!(tls_version_rank(""), None);
    }

    #[test]
    fn protocol_versions_selects_the_rustls_set_node_would() {
        use rustls::ProtocolVersion::{TLSv1_2, TLSv1_3};
        // Node's default range: min TLSv1.2, max TLSv1.3 -> both, high-to-low.
        assert_eq!(selected(None, None), Ok(vec![TLSv1_3, TLSv1_2]));
        // Pin one version each way.
        assert_eq!(selected(Some("TLSv1.3"), None), Ok(vec![TLSv1_3]));
        assert_eq!(selected(None, Some("TLSv1.2")), Ok(vec![TLSv1_2]));
        assert_eq!(
            selected(Some("TLSv1.2"), Some("TLSv1.2")),
            Ok(vec![TLSv1_2])
        );
        assert_eq!(
            selected(Some("TLSv1.3"), Some("TLSv1.3")),
            Ok(vec![TLSv1_3])
        );
        // A floor below 1.2 is clamped up to 1.2 (rustls offers nothing lower),
        // which is what Node negotiates too when the peer speaks 1.2+.
        assert_eq!(selected(Some("TLSv1"), None), Ok(vec![TLSv1_3, TLSv1_2]));
        assert_eq!(
            selected(Some("TLSv1.1"), Some("TLSv1.2")),
            Ok(vec![TLSv1_2])
        );
    }

    #[test]
    fn protocol_versions_is_empty_when_no_offerable_version_remains() {
        // A ceiling below rustls's 1.2 floor: nothing to offer.
        assert!(selected(None, Some("TLSv1")).is_err());
        assert!(selected(None, Some("TLSv1.1")).is_err());
        // The same ceiling with an explicit floor at or below it: a well-formed
        // range (min <= max) that rustls still cannot offer any version of. This
        // is the one shape where the 1.2 clamp decides the result -- without
        // it the range would resolve to an EMPTY version list, which rustls's
        // builder refuses -- so it is what keeps the clamp load-bearing.
        assert!(selected(Some("TLSv1"), Some("TLSv1.1")).is_err());
        assert!(selected(Some("TLSv1"), Some("TLSv1")).is_err());
        assert!(selected(Some("TLSv1.1"), Some("TLSv1.1")).is_err());
        // min above max.
        assert!(selected(Some("TLSv1.3"), Some("TLSv1.2")).is_err());
        // An unparseable name (the JS layer validates first, but the range
        // resolver refuses it rather than trusting it) is "no protocols".
        assert!(selected(Some("TLSv9"), None).is_err());
        assert!(selected(None, Some("bogus")).is_err());
    }

    /// Every fatal alert a rustls io error carries keys to Node's code for it
    /// -- OpenSSL 3's spellings, measured for each description (case 180) --
    /// and an io error that carries no alert keys to nothing.
    #[test]
    fn received_alerts_map_to_nodes_codes() {
        use rustls::AlertDescription as A;
        let wrapped = |alert: A| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                rustls::Error::AlertReceived(alert),
            )
        };
        assert_eq!(
            received_alert(&wrapped(A::ProtocolVersion)),
            Some(A::ProtocolVersion)
        );
        for (alert, code) in [
            (A::ProtocolVersion, "ERR_SSL_TLSV1_ALERT_PROTOCOL_VERSION"),
            (
                A::HandshakeFailure,
                "ERR_SSL_SSL/TLS_ALERT_HANDSHAKE_FAILURE",
            ),
            (A::BadCertificate, "ERR_SSL_SSL/TLS_ALERT_BAD_CERTIFICATE"),
            (A::UnknownCA, "ERR_SSL_TLSV1_ALERT_UNKNOWN_CA"),
            (A::UnrecognisedName, "ERR_SSL_TLSV1_UNRECOGNIZED_NAME"),
            (
                A::MissingExtension,
                "ERR_SSL_TLSV13_ALERT_MISSING_EXTENSION",
            ),
            (
                A::CertificateRequired,
                "ERR_SSL_TLSV13_ALERT_CERTIFICATE_REQUIRED",
            ),
            (
                A::NoApplicationProtocol,
                "ERR_SSL_TLSV1_ALERT_NO_APPLICATION_PROTOCOL",
            ),
        ] {
            assert_eq!(alert_code(alert), Some(code), "{alert:?}");
            let outcome = alert_outcome(alert);
            assert!(
                matches!(&outcome, OpOutcome::NodeFailed { code: c, .. } if c == code),
                "{alert:?}: {outcome:?}"
            );
        }
        // A description OpenSSL cannot name, and close_notify sent as
        // fatal: EPROTO with no syscall, for the JS side to shape as Node's
        // disconnect or as the failed write's.
        assert_eq!(alert_code(A::CloseNotify), None);
        assert_eq!(alert_code(A::Unknown(200)), None);
        assert!(matches!(
            alert_outcome(A::Unknown(200)),
            OpOutcome::NodeFailed { code, syscall: None, .. } if code == "EPROTO"
        ));
        assert!(matches!(
            disconnected_before_secure(),
            OpOutcome::NodeFailed { code, syscall: None, .. } if code == "ECONNRESET"
        ));
        // No alert in an errno.
        let refused = std::io::Error::from_raw_os_error(10061);
        assert_eq!(received_alert(&refused), None);
    }

    /// A server with no version to offer answers the ClientHello with a
    /// `protocol_version` alert and closes, and a client that reaches it
    /// reports Node's `ERR_SSL_TLSV1_ALERT_PROTOCOL_VERSION` -- the alert
    /// bytes, their delivery before the close, and the client-side mapping
    /// in one: a wrong record would surface as a different rustls error, a
    /// dropped mapping as `EIO`, and an unanswered socket would hang here.
    #[tokio::test]
    async fn refused_no_protocols_connection_reports_the_alert_code() {
        let registry: TlsRegistry = Arc::new(Mutex::new(TlsState::default()));
        let ids = Arc::new(AtomicU64::new(1));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            refuse_no_protocols(crate::tcp::PlainStream::Tcp(tcp)).await;
        });
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tls_connect(
                registry,
                ids,
                "127.0.0.1".into(),
                port,
                Some("localhost".into()),
                Some(CERT.into()),
                true,
                None,
                true,
                None,
                None,
                crate::net_connect::DEFAULT_ATTEMPT_TIMEOUT,
            ),
        )
        .await
        .expect("a refused connection must not hang");
        match outcome {
            OpOutcome::NodeFailed { code, .. } => {
                assert_eq!(code, "ERR_SSL_TLSV1_ALERT_PROTOCOL_VERSION")
            }
            other => panic!("expected the alert code, got {other:?}"),
        }
    }

    /// A plain rustls server config for the test certificate (TLS 1.2 and
    /// 1.3, no client authentication).
    fn test_server_config() -> Arc<rustls::ServerConfig> {
        let certs = rustls_pemfile::certs(&mut BufReader::new(CERT.as_bytes()))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let key = rustls_pemfile::private_key(&mut BufReader::new(KEY.as_bytes()))
            .unwrap()
            .unwrap();
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap();
        Arc::new(config)
    }

    /// Accepts N connections; each echoes its first read, waits for the
    /// client to finish (so a second client read can park), then closes.
    async fn echo_server(listener: tokio::net::TcpListener, connections: usize) {
        let acceptor = tokio_rustls::TlsAcceptor::from(test_server_config());
        for _ in 0..connections {
            let (tcp, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut stream) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut buf = [0u8; 64];
                if let Ok(n) = stream.read(&mut buf).await {
                    let _ = stream.write_all(&buf[..n]).await;
                }
                let _ = stream.read(&mut buf).await;
                let _ = stream.shutdown().await;
            });
        }
    }

    /// What JS does for `tls.connect({ socket })`: pump a pipe's far end to
    /// and from a socket -- here a TCP stream to the server.
    async fn pump_pipe(pipes: crate::byte_pipe::Pipes, id: u64, tcp: tokio::net::TcpStream) {
        let (mut rd, mut wr) = tcp.into_split();
        let out_pipes = pipes.clone();
        let up = tokio::spawn(async move {
            loop {
                match crate::byte_pipe::out(out_pipes.clone(), id).await {
                    OpOutcome::Bytes(bytes) => {
                        if wr.write_all(&bytes).await.is_err() {
                            break;
                        }
                    }
                    _ => {
                        let _ = wr.shutdown().await;
                        break;
                    }
                }
            }
        });
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => {
                    crate::byte_pipe::input_end(pipes.clone(), id).await;
                    break;
                }
                Ok(n) => {
                    crate::byte_pipe::input(pipes.clone(), id, buf[..n].to_vec()).await;
                }
            }
        }
        let _ = up.await;
    }

    fn pipes() -> crate::byte_pipe::Pipes {
        Arc::new(Mutex::new(HashMap::new()))
    }

    /// `tls.connect({ socket })`: the handshake over a pipe verifies the
    /// server as a connection oam opened would, and the handle it registers
    /// is served by tls_read / tls_write / tls_shutdown / tls_close like any
    /// other, leaving nothing behind.
    #[tokio::test]
    async fn a_handshake_over_a_pipe_serves_like_a_connection() {
        let registry: TlsRegistry = Arc::new(Mutex::new(TlsState::default()));
        let ids = Arc::new(AtomicU64::new(1));
        let pipes = pipes();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(echo_server(listener, 1));

        let pipe = crate::byte_pipe::open(&pipes, &ids);
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let pump = tokio::spawn(pump_pipe(pipes.clone(), pipe, tcp));

        let OpOutcome::Json(payload) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tls_connect_over(
                registry.clone(),
                pipes.clone(),
                ids.clone(),
                pipe,
                "localhost".into(),
                Some(CERT.into()),
                true,
                None,
                true,
                None,
                None,
                Vec::new(),
            ),
        )
        .await
        .expect("the handshake completes") else {
            panic!("handshake failed");
        };
        let info: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(info["authorized"], true, "{payload}");
        assert!(info["authorizationError"].is_null(), "{payload}");
        assert!(
            info.get("remoteAddr").is_none(),
            "the socket's own: {payload}"
        );
        let handle = info["handle"].as_u64().unwrap();

        assert!(matches!(
            tls_write(registry.clone(), handle, b"ping".to_vec()).await,
            OpOutcome::Done
        ));
        assert!(matches!(
            tls_read(registry.clone(), handle, 64).await,
            OpOutcome::Bytes(b) if b == b"ping"
        ));
        assert!(matches!(
            tls_shutdown(registry.clone(), handle).await,
            OpOutcome::Done
        ));
        assert!(matches!(
            tls_read(registry.clone(), handle, 64).await,
            OpOutcome::Done
        ));
        tls_close(&registry, handle);
        tokio::time::timeout(std::time::Duration::from_secs(10), pump)
            .await
            .expect("the pump ends with the connection")
            .unwrap();
        assert!(crate::byte_pipe::close(&pipes, pipe));
        assert_eq!(crate::byte_pipe::open_count(&pipes), 0);
        assert_eq!(
            registry.lock().unwrap().bookkeeping(),
            (0, 0, 0, 0, 0),
            "(closed, cancel, in_flight, readers, writers)"
        );
    }

    /// A certificate the wrapped handshake does not trust fails with node's
    /// code, as a connection oam opened does, and registers nothing; a pipe
    /// that is gone fails without a handshake.
    #[tokio::test]
    async fn a_handshake_over_a_pipe_refuses_an_untrusted_certificate() {
        let registry: TlsRegistry = Arc::new(Mutex::new(TlsState::default()));
        let ids = Arc::new(AtomicU64::new(1));
        let pipes = pipes();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(echo_server(listener, 1));
        let pipe = crate::byte_pipe::open(&pipes, &ids);
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        tokio::spawn(pump_pipe(pipes.clone(), pipe, tcp));
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tls_connect_over(
                registry.clone(),
                pipes.clone(),
                ids.clone(),
                pipe,
                "localhost".into(),
                None,
                true,
                None,
                true,
                None,
                None,
                Vec::new(),
            ),
        )
        .await
        .expect("the refusal does not hang");
        match outcome {
            // The verifier's own verdict, as over a connection oam opened
            // (`untrusted_self_signed_certificate_is_depth_zero_self_signed`)
            // -- not whatever the transport reported once the handshake
            // was abandoned.
            OpOutcome::NodeFailed { code, message, .. } => {
                assert_eq!(code, "DEPTH_ZERO_SELF_SIGNED_CERT");
                assert_eq!(message, format!("self-signed certificate{SYSTEM_CA_HINT}"));
            }
            other => panic!("expected node's refusal, got {other:?}"),
        }
        assert_eq!(registry.lock().unwrap().bookkeeping(), (0, 0, 0, 0, 0));
        crate::byte_pipe::close(&pipes, pipe);

        let gone = tls_connect_over(
            registry.clone(),
            pipes.clone(),
            ids,
            pipe,
            "localhost".into(),
            None,
            true,
            None,
            true,
            None,
            None,
            Vec::new(),
        )
        .await;
        assert!(matches!(gone, OpOutcome::Failed(_)), "{gone:?}");
    }

    /// #139: every clean close leaves the registry empty -- no closed
    /// marker, no cancel Notify, no in-flight count -- whether the close
    /// came after EOF, while a read was parked, or before a late read.
    #[tokio::test]
    async fn closed_handles_leave_no_bookkeeping_behind() {
        let registry: TlsRegistry = Arc::new(Mutex::new(TlsState::default()));
        let ids = Arc::new(AtomicU64::new(1));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        const N: usize = 9;
        tokio::spawn(echo_server(listener, N));

        for i in 0..N {
            // The self-signed CA:TRUE certificate is trusted by name as the
            // server's own certificate -- what Node does with it as `ca`.
            let OpOutcome::Json(payload) = tls_connect(
                registry.clone(),
                ids.clone(),
                "127.0.0.1".into(),
                port,
                Some("localhost".into()),
                Some(CERT.into()),
                true,
                None,
                true,
                None,
                None,
                crate::net_connect::DEFAULT_ATTEMPT_TIMEOUT,
            )
            .await
            else {
                panic!("connect failed");
            };
            let info: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(info["authorized"], true, "{payload}");
            assert!(info["authorizationError"].is_null(), "{payload}");
            let handle = info["handle"].as_u64().unwrap();

            assert!(matches!(
                tls_write(registry.clone(), handle, b"ping".to_vec()).await,
                OpOutcome::Done
            ));
            assert!(matches!(
                tls_read(registry.clone(), handle, 64).await,
                OpOutcome::Bytes(b) if b == b"ping"
            ));
            match i % 3 {
                0 => {
                    // Our FIN, the server's close_notify, EOF, then close.
                    assert!(matches!(
                        tls_shutdown(registry.clone(), handle).await,
                        OpOutcome::Done
                    ));
                    assert!(matches!(
                        tls_read(registry.clone(), handle, 64).await,
                        OpOutcome::Done
                    ));
                    tls_close(&registry, handle);
                }
                1 => {
                    // Close while a read is parked: the closed marker's
                    // one legitimate use, cleared by the woken read.
                    let parked = tokio::spawn(tls_read(registry.clone(), handle, 64));
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                    tls_close(&registry, handle);
                    assert!(matches!(parked.await.unwrap(), OpOutcome::Done));
                }
                _ => {
                    // Close first; a read that lands afterwards must fail
                    // without minting a cancel Notify.
                    tls_close(&registry, handle);
                    assert!(matches!(
                        tls_read(registry.clone(), handle, 64).await,
                        OpOutcome::Failed(_)
                    ));
                }
            }
        }

        let bookkeeping = registry.lock().unwrap().bookkeeping();
        assert_eq!(
            bookkeeping,
            (0, 0, 0, 0, 0),
            "(closed, cancel, in_flight, readers, writers)"
        );
    }

    /// #139, the duplex case: a TLS handle closed while BOTH a read and a
    /// write are in flight (in_flight == 2) keeps its closed marker until
    /// the SECOND half returns. This is an HTTPS request streaming a body
    /// while reading the response, destroyed mid-flight: the read is woken
    /// by the close and returns first, the write drains later. If the marker
    /// cleared on the first half back, the second would reinsert its half
    /// after close and resurrect the handle -- the surviving TlsReader/
    /// TlsWriter (and the BiLock, so the socket never closes and the process
    /// hangs at exit) leaking, which is precisely what #139 documents for
    /// tls. Driven through the real take/close/reinsert/release primitives
    /// the ops use; the awaits between are irrelevant to the bookkeeping.
    #[tokio::test]
    async fn a_close_with_both_halves_in_flight_clears_only_on_the_last() {
        let registry: TlsRegistry = Arc::new(Mutex::new(TlsState::default()));
        let ids = Arc::new(AtomicU64::new(1));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(echo_server(listener, 1));

        let OpOutcome::Json(payload) = tls_connect(
            registry.clone(),
            ids.clone(),
            "127.0.0.1".into(),
            port,
            Some("localhost".into()),
            Some(CERT.into()),
            true,
            None,
            true,
            None,
            None,
            crate::net_connect::DEFAULT_ATTEMPT_TIMEOUT,
        )
        .await
        else {
            panic!("connect failed");
        };
        let info: serde_json::Value = serde_json::from_str(&payload).unwrap();
        let handle = info["handle"].as_u64().unwrap();

        // A read op and a write op each check out their half (in_flight ==
        // 2), each behind an `InFlight` guard, exactly as tls_read/tls_write.
        let reader = registry.lock().unwrap().take_reader(handle).unwrap();
        let g_read = InFlight {
            registry: registry.clone(),
            handle,
        };
        let writer = registry.lock().unwrap().take_writer(handle).unwrap();
        let g_write = InFlight {
            registry: registry.clone(),
            handle,
        };
        assert_eq!(
            registry.lock().unwrap().in_flight.get(&handle).copied(),
            Some(2),
            "both halves in flight for this handle"
        );

        // Close: the marker is set because a half is still out.
        tls_close(&registry, handle);
        assert_eq!(
            registry.lock().unwrap().bookkeeping().0,
            1,
            "marker set while a half is in flight"
        );

        // The read op returns first (woken by the close): reinsert drops the
        // half (closed), the guard releases -> in_flight 2->1, marker STAYS.
        assert!(
            !reinsert_reader(&registry, handle, reader),
            "read half dropped, not reinserted"
        );
        drop(g_read);
        let bk = registry.lock().unwrap().bookkeeping();
        assert_eq!(bk.0, 1, "marker must survive the first half back");
        assert_eq!(bk.2, 1, "one half still in flight");

        // The write op returns: the last half back clears the marker.
        assert!(
            !reinsert_writer(&registry, handle, writer),
            "write half dropped, not reinserted"
        );
        drop(g_write);
        assert_eq!(
            registry.lock().unwrap().bookkeeping(),
            (0, 0, 0, 0, 0),
            "(closed, cancel, in_flight, readers, writers)"
        );
    }

    /// A write the peer is not draining holds the write half for as long
    /// as the peer likes -- and with it the split stream, so the socket
    /// stays open and the op pending. `tls_close` ends it, as it ends a
    /// parked read: the write fails as on a handle that is gone, and
    /// nothing of the handle is left behind.
    #[tokio::test]
    async fn a_close_ends_a_write_the_peer_is_not_draining() {
        let registry: TlsRegistry = Arc::new(Mutex::new(TlsState::default()));
        let ids = Arc::new(AtomicU64::new(1));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Finishes the handshake, then holds the connection without
        // reading a byte until the test lets it go.
        let (let_go, held) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let acceptor = tokio_rustls::TlsAcceptor::from(test_server_config());
            let (tcp, _) = listener.accept().await.unwrap();
            let stream = acceptor.accept(tcp).await;
            let _ = held.await;
            drop(stream);
        });

        let OpOutcome::Json(payload) = tls_connect(
            registry.clone(),
            ids.clone(),
            "127.0.0.1".into(),
            port,
            Some("localhost".into()),
            Some(CERT.into()),
            true,
            None,
            true,
            None,
            None,
            crate::net_connect::DEFAULT_ATTEMPT_TIMEOUT,
        )
        .await
        else {
            panic!("connect failed");
        };
        let info: serde_json::Value = serde_json::from_str(&payload).unwrap();
        let handle = info["handle"].as_u64().unwrap();

        // Far more than the socket buffers of both ends hold.
        let parked = tokio::spawn(tls_write(
            registry.clone(),
            handle,
            vec![0u8; 64 * 1024 * 1024],
        ));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !parked.is_finished(),
            "the write waits on a peer that reads nothing"
        );
        tls_close(&registry, handle);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), parked)
            .await
            .expect("the close ends the parked write")
            .unwrap();
        assert!(matches!(outcome, OpOutcome::Failed(_)), "{outcome:?}");
        assert_eq!(
            registry.lock().unwrap().bookkeeping(),
            (0, 0, 0, 0, 0),
            "(closed, cancel, in_flight, readers, writers)"
        );
        // A write or a shutdown that lands after the close parks on nothing.
        assert!(matches!(
            tls_write(registry.clone(), handle, b"late".to_vec()).await,
            OpOutcome::Failed(_)
        ));
        assert!(matches!(
            tls_shutdown(registry.clone(), handle).await,
            OpOutcome::Done
        ));
        assert_eq!(registry.lock().unwrap().bookkeeping(), (0, 0, 0, 0, 0));

        let _ = let_go.send(());
        server.await.unwrap();
    }

    /// The negotiated ALPN name is reported one byte per code point, the
    /// way `parse_alpn_protocols` took the names offered: one with bytes
    /// above 0x7f (a Buffer entry) comes back equal to what was offered.
    #[tokio::test]
    async fn a_negotiated_alpn_name_comes_back_byte_for_byte() {
        let registry: TlsRegistry = Arc::new(Mutex::new(TlsState::default()));
        let ids = Arc::new(AtomicU64::new(1));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let offered = parse_alpn_protocols("[\"x\u{e9}\u{ff}\"]").unwrap();
        assert_eq!(offered, vec![vec![b'x', 0xe9, 0xff]]);
        let mut config = rustls::ServerConfig::clone(&test_server_config());
        config.alpn_protocols = offered.clone();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            if let Ok(mut stream) = acceptor.accept(tcp).await {
                let mut buf = [0u8; 16];
                let _ = stream.read(&mut buf).await;
            }
        });

        let OpOutcome::Json(payload) = tls_connect_pinned(
            registry.clone(),
            ids.clone(),
            "127.0.0.1".into(),
            port,
            Some("localhost".into()),
            Some(CERT.into()),
            true,
            None,
            true,
            None,
            None,
            crate::net_connect::DEFAULT_ATTEMPT_TIMEOUT,
            None,
            None,
            offered,
        )
        .await
        else {
            panic!("connect failed");
        };
        let info: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(info["alpnProtocol"], "x\u{e9}\u{ff}", "{payload}");
        tls_close(&registry, info["handle"].as_u64().unwrap());
    }

    /// The verifier's verdict drives `authorized` / `authorizationError`
    /// in advisory mode and rejects the handshake otherwise.
    #[tokio::test]
    async fn untrusted_self_signed_certificate_is_depth_zero_self_signed() {
        let registry: TlsRegistry = Arc::new(Mutex::new(TlsState::default()));
        let ids = Arc::new(AtomicU64::new(1));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(echo_server(listener, 3));

        let connect = |ca: Option<&str>, reject: bool, sni: &str| {
            tls_connect(
                registry.clone(),
                ids.clone(),
                "127.0.0.1".into(),
                port,
                Some(sni.into()),
                ca.map(String::from),
                reject,
                None,
                true,
                None,
                None,
                crate::net_connect::DEFAULT_ATTEMPT_TIMEOUT,
            )
        };
        match connect(None, true, "localhost").await {
            OpOutcome::NodeFailed {
                code,
                message,
                syscall,
                path,
                errno,
                hostname,
                address,
                port,
                dest,
                win_error,
            } => {
                assert_eq!(code, "DEPTH_ZERO_SELF_SIGNED_CERT");
                assert_eq!(message, format!("self-signed certificate{SYSTEM_CA_HINT}"));
                assert_eq!((syscall, path, errno, dest), (None, None, None, None));
                assert_eq!((hostname, address, port), (None, None, None));
                assert_eq!(win_error, None);
            }
            other => panic!("expected a node-coded rejection, got {other:?}"),
        }
        match connect(None, false, "localhost").await {
            OpOutcome::Json(payload) => {
                let info: serde_json::Value = serde_json::from_str(&payload).unwrap();
                assert_eq!(info["authorized"], false, "{payload}");
                assert_eq!(
                    info["authorizationError"], "DEPTH_ZERO_SELF_SIGNED_CERT",
                    "{payload}"
                );
                tls_close(&registry, info["handle"].as_u64().unwrap());
            }
            other => panic!("advisory mode must connect, got {other:?}"),
        }
        // Trusted by name but presented for the wrong host: Node's
        // checkServerIdentity error, with its exact message (this
        // certificate has no SAN, so the CN is what it is matched against).
        // The refusal carries the peer certificate out, for Node's err.cert
        // (#198): a `NodeCertRefused` whose `peer_certificates` is the leaf.
        match connect(Some(CERT), true, "example.com").await {
            OpOutcome::NodeCertRefused {
                code,
                message,
                peer_certificates,
                ..
            } => {
                assert_eq!(code, "ERR_TLS_CERT_ALTNAME_INVALID");
                assert_eq!(
                    message,
                    "Hostname/IP does not match certificate's altnames: Host: example.com. is not cert's CN: localhost"
                );
                assert_eq!(peer_certificates.len(), 1, "the leaf it refused");
            }
            other => panic!("expected a hostname rejection, got {other:?}"),
        }
    }

    /// A `servername` rustls will not take as a DNS name still connects,
    /// as in node v22.23.5 (measured against a certificate for `localhost`):
    /// no SNI goes out, and checkServerIdentity judges the name as given --
    /// `127.1` is refused as a non-canonical IP address, a fullwidth
    /// `localhost` is accepted (the WHATWG spelling matches), and `a/b` is a
    /// name mismatch. A DNS name still goes out as the SNI.
    #[tokio::test]
    async fn a_servername_rustls_refuses_is_judged_by_node_s_name_check() {
        let registry: TlsRegistry = Arc::new(Mutex::new(TlsState::default()));
        let ids = Arc::new(AtomicU64::new(1));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sni_tx, mut sni_rx) = tokio::sync::mpsc::unbounded_channel::<Option<String>>();
        // The SNI is read off the ClientHello, before the handshake that a
        // refusing client aborts.
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let sni_tx = sni_tx.clone();
                tokio::spawn(async move {
                    let lazy = tokio_rustls::LazyConfigAcceptor::new(
                        rustls::server::Acceptor::default(),
                        tcp,
                    );
                    let Ok(start) = lazy.await else {
                        let _ = sni_tx.send(Some("<no ClientHello>".to_string()));
                        return;
                    };
                    let _ = sni_tx.send(start.client_hello().server_name().map(String::from));
                    let Ok(mut stream) = start.into_stream(test_server_config()).await else {
                        return;
                    };
                    let mut buf = [0u8; 16];
                    let _ = stream.read(&mut buf).await;
                });
            }
        });
        let connect = |reject: bool, sni: &str| {
            tls_connect(
                registry.clone(),
                ids.clone(),
                "127.0.0.1".into(),
                port,
                Some(sni.into()),
                Some(CERT.into()),
                reject,
                None,
                true,
                None,
                None,
                crate::net_connect::DEFAULT_ATTEMPT_TIMEOUT,
            )
        };
        let accepted = |outcome: OpOutcome| match outcome {
            OpOutcome::Json(payload) => {
                let info: serde_json::Value = serde_json::from_str(&payload).unwrap();
                tls_close(&registry, info["handle"].as_u64().unwrap());
                info
            }
            other => panic!("expected a connection, got {other:?}"),
        };

        for name in ["127.1", "5", "0x7f.1"] {
            match connect(true, name).await {
                OpOutcome::NodeCertRefused { code, message, .. } => {
                    assert_eq!(code, "ERR_TLS_CERT_ALTNAME_INVALID", "{name}");
                    assert_eq!(
                        message,
                        "Hostname/IP does not match certificate's altnames: Host is a non-canonical IP address",
                        "{name}"
                    );
                }
                other => panic!("{name}: expected a hostname rejection, got {other:?}"),
            }
            assert_eq!(sni_rx.recv().await, Some(None), "{name}: no SNI");
        }

        let fullwidth = "\u{ff4c}\u{ff4f}\u{ff43}\u{ff41}\u{ff4c}\u{ff48}\u{ff4f}\u{ff53}\u{ff54}";
        let info = accepted(connect(true, fullwidth).await);
        assert_eq!(info["authorized"], true, "{info}");
        assert_eq!(sni_rx.recv().await, Some(None));

        let info = accepted(connect(false, "a/b").await);
        assert_eq!(info["authorized"], false, "{info}");
        assert_eq!(info["authorizationError"], "ERR_TLS_CERT_ALTNAME_INVALID");
        assert_eq!(sni_rx.recv().await, Some(None));

        let info = accepted(connect(true, "localhost").await);
        assert_eq!(info["authorized"], true, "{info}");
        assert_eq!(sni_rx.recv().await, Some(Some("localhost".to_string())));
    }

    /// `domain_to_ascii` against node v26.13.1's `url.domainToASCII` on the
    /// same inputs (its hostname setter, not the bare host parser). The
    /// `xn--`, Bidi and ZWJ rows are where node 26's ada 4 parts from ada 3.
    #[test]
    fn domain_to_ascii_is_nodes_hostname_setter() {
        let cases = [
            ("a/b", "a"),
            ("a b", ""),
            ("127.1", "127.0.0.1"),
            ("\u{ff15}", "0.0.0.5"),
            ("0x7f.1", "127.0.0.1"),
            (
                "\u{ff4c}\u{ff4f}\u{ff43}\u{ff41}\u{ff4c}\u{ff48}\u{ff4f}\u{ff53}\u{ff54}",
                "localhost",
            ),
            ("x..y", "x..y"),
            ("-x", "-x"),
            ("a_b", "a_b"),
            ("1.2.3.4.5", ""),
            ("a%41", "aa"),
            ("a?b", "a"),
            ("a#b", "a"),
            ("a\\b", "a"),
            ("xn--a", "xn--a"),
            ("XN--A", "xn--a"),
            ("xn--", "xn--"),
            ("xn--1ug", "xn--1ug"),
            ("xn--ab--c", "xn--ab--c"),
            ("\u{663}", ""),
            ("\u{5d0}a", ""),
            ("a\u{200d}b", ""),
            ("a:1", ""),
            ("[::1]", "[::1]"),
            ("::1", ""),
            ("a\tb", "ab"),
            ("a\nb", "ab"),
            ("\tlocalhost", "localhost"),
            (" a", ""),
            ("a ", ""),
            ("[::1]:80", ""),
            ("[::1", ""),
            ("a@b", ""),
            ("/a", ""),
            ("?a", ""),
            ("a:", ""),
            ("A.COM.", "a.com."),
            ("%61", "a"),
            ("a%2fb", ""),
            ("a%3ab", ""),
            ("[::1]/x", "[::1]"),
            ("a.b/c:1", "a.b"),
            ("\u{0}a", ""),
            ("\u{df}.de", "xn--zca.de"),
            ("xn--nxasmq6b", "xn--nxasmq6b"),
        ];
        for (input, want) in cases {
            assert_eq!(domain_to_ascii(input), want, "{input:?}");
        }
    }
}

#[cfg(test)]
mod node_names {
    use super::*;
    use rustls::CipherSuite as S;
    use rustls::NamedGroup as G;
    use rustls::ProtocolVersion as V;

    fn names(suite: S) -> (String, String) {
        cipher_names(suite)
    }

    #[test]
    fn protocol_names_are_openssls() {
        assert_eq!(protocol_name(V::TLSv1_3), "TLSv1.3");
        assert_eq!(protocol_name(V::TLSv1_2), "TLSv1.2");
        assert_eq!(protocol_name(V::TLSv1_1), "TLSv1.1");
        assert_eq!(protocol_name(V::TLSv1_0), "TLSv1");
    }

    // Node's getCipher() after a TLS 1.3 handshake (probed on v22.22.2):
    // name and standardName are both the IANA spelling.
    #[test]
    fn tls13_suites_have_one_name() {
        for (suite, expected) in [
            (S::TLS13_AES_128_GCM_SHA256, "TLS_AES_128_GCM_SHA256"),
            (S::TLS13_AES_256_GCM_SHA384, "TLS_AES_256_GCM_SHA384"),
            (
                S::TLS13_CHACHA20_POLY1305_SHA256,
                "TLS_CHACHA20_POLY1305_SHA256",
            ),
        ] {
            assert_eq!(names(suite), (expected.to_string(), expected.to_string()));
        }
    }

    // A TLS 1.2 handshake (a Node server pinned with maxVersion) reports
    // OpenSSL's name next to the IANA standardName -- probed:
    // ECDHE-RSA-AES128-GCM-SHA256 / TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256.
    // A pinned 1.2 handshake reaches one of them end to end (conformance
    // case 178 holds the negotiated name to Node's); the other five are
    // covered here.
    #[test]
    fn tls12_suites_carry_openssl_and_iana_names() {
        for (suite, name, standard) in [
            (
                S::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
                "ECDHE-RSA-AES128-GCM-SHA256",
                "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
            ),
            (
                S::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
                "ECDHE-RSA-AES256-GCM-SHA384",
                "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
            ),
            (
                S::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
                "ECDHE-RSA-CHACHA20-POLY1305",
                "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256",
            ),
            (
                S::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
                "ECDHE-ECDSA-AES128-GCM-SHA256",
                "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
            ),
            (
                S::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
                "ECDHE-ECDSA-AES256-GCM-SHA384",
                "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
            ),
            (
                S::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
                "ECDHE-ECDSA-CHACHA20-POLY1305",
                "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
            ),
        ] {
            assert_eq!(names(suite), (name.to_string(), standard.to_string()));
        }
    }

    // Every suite the ring provider can negotiate is in the table: none falls
    // through to rustls's own spelling.
    #[test]
    fn every_ring_suite_is_tabled() {
        for suite in rustls::crypto::ring::ALL_CIPHER_SUITES {
            let (name, standard) = names(suite.suite());
            assert!(
                !name.starts_with("TLS13_") && !name.contains("_WITH_"),
                "{name}"
            );
            assert!(standard.starts_with("TLS_"), "{standard}");
        }
    }

    #[test]
    fn ephemeral_key_info_is_openssls() {
        assert_eq!(
            ephemeral_key_info(G::X25519),
            Some(serde_json::json!({ "type": "ECDH", "name": "X25519", "size": 253 }))
        );
        assert_eq!(
            ephemeral_key_info(G::secp256r1),
            Some(serde_json::json!({ "type": "ECDH", "name": "prime256v1", "size": 256 }))
        );
        assert_eq!(
            ephemeral_key_info(G::secp384r1),
            Some(serde_json::json!({ "type": "ECDH", "name": "secp384r1", "size": 384 }))
        );
        assert_eq!(
            ephemeral_key_info(G::X25519MLKEM768),
            Some(serde_json::json!({ "type": "TLSGroup", "name": "X25519MLKEM768" }))
        );
        // Every group oam's provider offers has a Node name.
        for group in &node_crypto_provider().kx_groups {
            assert!(
                ephemeral_key_info(group.name()).is_some(),
                "{:?}",
                group.name()
            );
        }
    }

    #[test]
    fn peer_chain_is_base64_der_leaf_first() {
        let leaf = rustls::pki_types::CertificateDer::from(vec![0x30, 0x03, 0x02, 0x01, 0x01]);
        let ca = rustls::pki_types::CertificateDer::from(vec![0x30, 0x00]);
        assert_eq!(peer_certificates_b64(None), None);
        assert_eq!(peer_certificates_b64(Some(&[])), None);
        assert_eq!(
            peer_certificates_b64(Some(&[leaf, ca])),
            Some(vec!["MAMCAQE=".to_string(), "MAA=".to_string()])
        );
    }
}
