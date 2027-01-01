//! Talking to an npm registry: fetch a packument, decode it.
//!
//! One job, and it is deliberately narrow. This module turns a package name
//! into a parsed packument, over the same HTTP client `oam install` uses (so
//! one TLS setup, one user agent, and the `#173` no-`accept-encoding` stance
//! stays a decision made in one place). It does not pick a version
//! ([`crate::pick`] does), does not place anything in a tree (the resolver
//! does), and does not download tarballs (`oam install` does).
//!
//! # What the request looks like, and why
//!
//! The `Accept` header is npm's, verbatim from pacote's `corgiDoc`:
//!
//! ```text
//! application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8, */*
//! ```
//!
//! The abbreviated ("corgi") document is what a resolver wants -- it drops
//! `readme`, `scripts`, `dist.unpackedSize` and the rest of what only a
//! website needs -- and asking with the weights above means a registry that
//! does not understand the media type still answers with full JSON instead of
//! failing.
//!
//! # gzip
//!
//! Packuments may be gzip-encoded, and unlike tarballs that is a per-request
//! choice a client makes by offering it: `#173` removed reqwest's
//! `accept-encoding` because the *installer* was sending it on tarball GETs
//! and then failing to decode what came back. Here the header is set
//! explicitly and the body is decoded explicitly, so there is no way for an
//! encoded body to reach a caller that did not ask for one. A response that
//! arrives encoded anyway is decoded when the header says gzip and refused
//! with a clear error otherwise -- never passed through silently.
//!
//! # The ETag packument cache
//!
//! When a cache directory is supplied ([`Registry::with_cache_dir`]) and the
//! registry has no credential, a successful packument with an `ETag` is kept
//! in [`crate::packument_cache`] and the next fetch sends `If-None-Match`:
//! `304 Not Modified` serves the stored document (no body), `200` replaces
//! it. A registry with a credential is never cached on disk. A registry with
//! no cache dir (the default, and every test that does not ask for one)
//! fetches fresh every time.
//!
//! `.npmrc` IS handled, in [`crate::npmrc`]: a private registry, a scoped
//! registry, and a `//host/:_authToken` credential are read there and the
//! credential is attached here ([`Registry::with_credential`]). Still NOT
//! handled, and named so rather than silently ignored: `proxy`, `cert`/`key`,
//! `cafile`, `strict-ssl=false`, and `username`/`_password` basic-auth pairs
//! ([`crate::npmrc`] reports each by name through `ignored_keys`).

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;

/// The public registry, npm's own default.
pub const DEFAULT_REGISTRY: &str = "https://registry.npmjs.org";

/// npm's `Accept` header for a packument, from pacote's `corgiDoc`.
///
/// The abbreviated document first, full JSON second, `*/*` last: a registry
/// that does not serve the install-v1 type falls back rather than failing,
/// which is why npm's own string carries the weights.
pub const PACKUMENT_ACCEPT: &str =
    "application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8, */*";

/// The media type of the abbreviated ("corgi") packument, without weights.
pub const ABBREVIATED_TYPE: &str = "application/vnd.npm.install-v1+json";

/// Why a packument could not be fetched.
#[derive(Debug, thiserror::Error)]
pub enum RegistryClientError {
    /// The registry URL is not usable.
    #[error("{url:?} is not a usable registry URL: {reason}")]
    BadRegistryUrl {
        /// The URL as configured.
        url: String,
        /// What is wrong with it.
        reason: String,
    },
    /// The package name cannot be put in a URL path.
    #[error("{name:?} is not a package name that can be requested")]
    BadPackageName {
        /// The name as given.
        name: String,
    },
    /// The request failed, or answered with a non-success status.
    #[error("{message}")]
    Http {
        /// A message naming the URL and the cause.
        message: String,
        /// Whether the caller could sensibly try again (5xx, 408, 429).
        transient: bool,
    },
    /// A 404: the package does not exist at this registry.
    #[error("{name} was not found at {registry}")]
    NotFound {
        /// The package name.
        name: String,
        /// The registry that was asked.
        registry: String,
    },
    /// The body could not be decoded (gzip, or not JSON at all).
    #[error("the registry response for {name} could not be read: {reason}")]
    Decode {
        /// The package name.
        name: String,
        /// What went wrong.
        reason: String,
    },
}

/// What one packument request answered with.
enum Fetched {
    /// A `200` body (decoded) and the `ETag` header it carried, if any.
    Body { value: Value, etag: Option<String> },
    /// A `304 Not Modified`: the cached document the request validated
    /// against is still current.
    NotModified,
}

/// A registry, with the client and base URL a fetch needs.
///
/// The client is **injected**, not built here: oam has exactly one place that
/// decides how it speaks HTTPS (rustls with the ring provider -- reqwest's
/// default aws-lc-rs fails to build under MSVC on ARM64 -- plus the timeouts
/// and the user agent), and that is `oam_loader::install::build_http_client`,
/// which `oam install` and `oam self-update` already share. Building a second
/// client here would be a second place for that policy to drift, and the
/// failure mode is the one that already shipped once: a provider that
/// compiles everywhere except one target.
///
/// So a caller supplies the client. The `Accept` and `Accept-Encoding`
/// headers this module sets are per-request and deliberately NOT part of the
/// shared client: `#173` removed reqwest's implicit `accept-encoding` so an
/// encoded body could never reach a reader that did not ask for one, and
/// re-adding it to the shared client would undo that for tarballs too.
pub struct Registry {
    client: reqwest::Client,
    base: String,
    /// The credential to send this registry's requests, if any.
    ///
    /// Resolved ONCE, against this registry's own base URL, when the registry
    /// is built -- not per request. That is deliberate: the value is a
    /// property of "which host am I talking to", and resolving it per request
    /// would invite a future change that read the credential for a URL it was
    /// not built for.
    credential: Option<crate::npmrc::Credential>,
    /// Where the ETag packument cache lives, when one was supplied.
    ///
    /// `None` (the default) disables the disk cache entirely: every fetch is
    /// a fresh `GET`, exactly as before the cache existed. A registry with a
    /// credential never uses the cache even when a directory is set.
    packument_cache: Option<std::path::PathBuf>,
}

impl Registry {
    /// A registry at `base` (the public one when `base` is `None`), fetching
    /// through `client`.
    ///
    /// # Errors
    ///
    /// [`RegistryClientError::BadRegistryUrl`] when `base` is not an
    /// absolute `http`/`https` URL with a host and no query/fragment -- the
    /// same rule [`crate::npmrc`] applies to a `registry=` entry
    /// (`npmrc::validate_registry_url`), so the two cannot disagree. A
    /// relative URL would silently resolve against nothing, and `oam add`
    /// would report a confusing 404 instead of a misconfiguration.
    pub fn new(
        base: Option<&str>,
        client: reqwest::Client,
    ) -> Result<Registry, RegistryClientError> {
        let base = base.unwrap_or(DEFAULT_REGISTRY);
        let trimmed = crate::npmrc::validate_registry_url(base).map_err(|reason| {
            RegistryClientError::BadRegistryUrl {
                url: base.to_owned(),
                reason,
            }
        })?;
        Ok(Registry {
            client,
            base: trimmed,
            credential: None,
            packument_cache: None,
        })
    }

    /// The same registry, using `dir` as its ETag packument disk cache.
    ///
    /// `None` keeps the cache off. The directory itself is resolved by the
    /// caller (`oam_cli` puts it beside the tarball cache); this crate does
    /// not own the platform cache-root derivation.
    pub fn with_cache_dir(mut self, dir: Option<std::path::PathBuf>) -> Registry {
        self.packument_cache = dir;
        self
    }

    /// The same registry, sending `credential` on every request.
    ///
    /// The credential is validated against THIS registry's base URL at build
    /// time: if `credential` is not scoped to a prefix of `base`, it is
    /// dropped (and `None` returned), so a caller cannot accidentally hand a
    /// private host's token to the public registry by wiring the wrong pair.
    /// [`crate::npmrc::Npmrc::credential_for`] already does that check; this
    /// repeats it because `Registry` is a public type a caller may build
    /// directly.
    ///
    /// A credential whose prefix does not match this base is silently
    /// dropped rather than refused: the same `.npmrc` legitimately holds
    /// tokens for several hosts, and the caller resolving one of them is not
    /// an error.
    pub fn with_credential(mut self, credential: Option<&crate::npmrc::Credential>) -> Registry {
        self.credential = credential
            .filter(|credential| crate::npmrc::url_matches_prefix(&self.base, credential.prefix()))
            .cloned();
        self
    }

    /// Whether a credential is configured for this registry.
    pub fn has_credential(&self) -> bool {
        self.credential.is_some()
    }

    /// The registry's base URL, without a trailing slash.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// The URL of a package's packument: `/<escaped name>`, where a scope's
    /// `/` is `%2f` -- npm's own escaping, not a URL-encode of the whole
    /// name (`@types/node` becomes `@types%2fnode`, and the `@` stays).
    pub fn packument_url(&self, name: &str) -> Result<String, RegistryClientError> {
        let escaped = escape_name(name)?;
        Ok(format!("{}/{}", self.base, escaped))
    }

    /// Fetches and parses a package's packument.
    ///
    /// Asks for the abbreviated document (see the module docs) and follows
    /// pacote's fallback: a registry that answers `404` to the install-v1
    /// media type may simply not support it, so the request is retried once
    /// with `Accept: application/json` before a 404 is reported as a missing
    /// package. npm does the same (`this.fullMetadata = true; return
    /// this.packument()`).
    ///
    /// A transient failure (5xx, 408, 429) is retried up to `retries` times
    /// with a short backoff, matching the installer's policy. A `Retry-After`
    /// header carrying whole seconds replaces the default 500 ms pause for
    /// that retry (capped at 30 seconds; see [`retry_after`]).
    ///
    /// # Panics
    ///
    /// This calls `rt.block_on`, so it must NOT be called from inside an
    /// async tokio runtime context -- tokio panics there ("Cannot start a
    /// runtime from within a runtime"). Callers pass a dedicated runtime that
    /// they drive synchronously.
    ///
    /// # Errors
    ///
    /// See [`RegistryClientError`]. With a cache dir set (and no credential)
    /// a fetch the cache already holds revalidates with `If-None-Match` and
    /// can answer `304` with the stored document; otherwise every call is one
    /// (or two) requests.
    pub fn packument(
        &self,
        rt: &tokio::runtime::Runtime,
        name: &str,
        retries: usize,
    ) -> Result<Value, RegistryClientError> {
        match self.packument_cached(rt, name, PACKUMENT_ACCEPT, retries) {
            Err(RegistryClientError::NotFound { .. }) => {
                // Maybe the registry does not serve corgis. Ask for full
                // JSON once before calling the package missing.
                self.packument_cached(rt, name, "application/json", 0)
            }
            other => other,
        }
    }

    /// The cache directory this registry may use, or `None` when the cache is
    /// off or a credential is configured (a token grants access to documents
    /// an anonymous cache entry never saw, so credentialed fetches are never
    /// read from or written to the disk cache).
    fn usable_cache_dir(&self) -> Option<&std::path::Path> {
        if self.credential.is_some() {
            return None;
        }
        self.packument_cache.as_deref()
    }

    /// One packument fetch with an explicit `Accept`, through the ETag cache
    /// when one is usable.
    fn packument_cached(
        &self,
        rt: &tokio::runtime::Runtime,
        name: &str,
        accept: &str,
        retries: usize,
    ) -> Result<Value, RegistryClientError> {
        let cache_dir = self.usable_cache_dir();
        let key = cache_dir.map(|_| crate::packument_cache::key(&self.base, name, accept));
        let cached = match (cache_dir, &key) {
            (Some(dir), Some(key)) => crate::packument_cache::load(dir, key),
            _ => None,
        };
        let sent_validator = cached.as_ref().map(|entry| entry.etag.clone());
        match self.packument_with(rt, name, accept, retries, sent_validator.as_deref())? {
            Fetched::NotModified => Ok(cached
                .expect("a 304 is only honoured when a validator was sent")
                .packument),
            Fetched::Body { value, etag } => {
                if let (Some(dir), Some(key)) = (cache_dir, &key) {
                    match etag {
                        Some(etag) => crate::packument_cache::store(dir, key, &etag, &value),
                        // A fresh body with no validator: the old entry is
                        // stale, so it must not be revalidated again.
                        None => crate::packument_cache::remove(dir, key),
                    }
                }
                Ok(value)
            }
        }
    }

    /// One packument request with an explicit `Accept`.
    ///
    /// `validator` is the cached `ETag` to send as `If-None-Match`, when one
    /// is being revalidated.
    fn packument_with(
        &self,
        rt: &tokio::runtime::Runtime,
        name: &str,
        accept: &str,
        retries: usize,
        validator: Option<&str>,
    ) -> Result<Fetched, RegistryClientError> {
        let url = self.packument_url(name)?;
        let mut last: Option<RegistryClientError> = None;
        // How long to wait before the NEXT attempt, from the previous error:
        // `None` is a final error (stop now), `Some(pause)` is transient.
        let mut wait: Option<Duration> = None;
        for attempt in 0..=retries {
            if attempt > 0
                && let Some(pause) = wait.take()
            {
                std::thread::sleep(pause);
            }
            let outcome = rt.block_on(async {
                let mut request = self
                    .client
                    .get(&url)
                    .header(reqwest::header::ACCEPT, accept)
                    // Ask for gzip explicitly and decode it explicitly below:
                    // `#173` took reqwest's implicit accept-encoding away so
                    // that an encoded tarball could never reach the installer
                    // unasked. A packument is small and worth compressing, but
                    // the decision stays visible here rather than implicit.
                    .header(reqwest::header::ACCEPT_ENCODING, "gzip");
                // The credential, when one is scoped to this registry's host.
                // reqwest strips `Authorization` on a cross-host redirect
                // (redirect.rs's `remove_sensitive_headers`, which compares
                // scheme, host AND port), so a registry that redirects the
                // request elsewhere does not take the token with it.
                if let Some(credential) = &self.credential {
                    request = request.header(reqwest::header::AUTHORIZATION, credential.header());
                }
                // Revalidate against the cached document when there is one:
                // the `ETag` came from this registry's own earlier response
                // for this exact URL and Accept variant.
                if let Some(etag) = validator {
                    request = request.header(reqwest::header::IF_NONE_MATCH, etag);
                }
                let resp = request.send().await.map_err(|e| {
                    (
                        RegistryClientError::Http {
                            message: format!("request to {url}: {e}"),
                            transient: true,
                        },
                        Some(DEFAULT_RETRY_WAIT),
                    )
                })?;
                let status = resp.status();
                if status == reqwest::StatusCode::NOT_MODIFIED && validator.is_some() {
                    return Ok(Fetched::NotModified);
                }
                if status == reqwest::StatusCode::NOT_FOUND {
                    return Err((
                        RegistryClientError::NotFound {
                            name: name.to_owned(),
                            registry: self.base.clone(),
                        },
                        None,
                    ));
                }
                if !status.is_success() {
                    // A `304` is only a valid answer to a request that offered
                    // a validator: one with no `If-None-Match` sent is a
                    // registry mistake, and final (retrying cannot fix it).
                    let transient =
                        status != reqwest::StatusCode::NOT_MODIFIED && status_is_transient(status);
                    // A transient status honours `Retry-After` (whole seconds)
                    // when the registry sends one; otherwise the default pause.
                    let pause = transient
                        .then(|| retry_after(resp.headers()).unwrap_or(DEFAULT_RETRY_WAIT));
                    return Err((
                        RegistryClientError::Http {
                            message: format!("HTTP {status} for {url}"),
                            transient,
                        },
                        pause,
                    ));
                }
                // The encoding is read from the header, never guessed from
                // the bytes: a body that happens to look like gzip must not
                // be decoded, and one that claims gzip and is not must fail
                // rather than be passed on.
                let encoding = resp
                    .headers()
                    .get(reqwest::header::CONTENT_ENCODING)
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.trim().to_ascii_lowercase());
                // Read the validator BEFORE the body consumes the response:
                // it is what a future run revalidates against.
                let etag = resp
                    .headers()
                    .get(reqwest::header::ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let bytes = resp.bytes().await.map_err(|e| {
                    (
                        RegistryClientError::Decode {
                            name: name.to_owned(),
                            reason: format!("reading the body: {e}"),
                        },
                        Some(DEFAULT_RETRY_WAIT),
                    )
                })?;
                // `decode_body` reports a plain `RegistryClientError`, but this
                // closure's error type is `(RegistryClientError, Option<Duration>)`:
                // `Some` is a transient failure with the pause before the next
                // attempt, `None` is final. A body that did not decode is marked
                // transient like the read failure just above -- usually a
                // truncated or mis-encoded response from a proxy, which a
                // second request can clear, and at worst it costs the
                // configured retries before the real error surfaces.
                let decoded = decode_body(name, &bytes, encoding.as_deref())
                    .map_err(|e| (e, Some(DEFAULT_RETRY_WAIT)))?;
                Ok(Fetched::Body {
                    value: decoded,
                    etag,
                })
            });
            match outcome {
                Ok(fetched) => return Ok(fetched),
                Err((e, pause)) => {
                    if pause.is_none() {
                        return Err(e);
                    }
                    wait = pause;
                    last = Some(e);
                }
            }
        }
        Err(last.unwrap_or_else(|| RegistryClientError::Http {
            message: format!("no response from {url}"),
            transient: true,
        }))
    }
}

/// The default pause before a retry when the registry asks for nothing better.
const DEFAULT_RETRY_WAIT: Duration = Duration::from_millis(500);

/// The longest `Retry-After` pause honoured, so a registry asking for an hour
/// cannot hang a command for an hour.
const MAX_RETRY_WAIT_SECS: u64 = 30;

/// The shortest pause a `Retry-After: 0` becomes, so a zero-second request
/// does not spin in a hot loop.
const MIN_RETRY_WAIT: Duration = Duration::from_millis(50);

/// The pause a `Retry-After` response header asks for, when it is a number of
/// whole seconds (`Retry-After: 2` -> 2 s, capped at 30 s). An HTTP-date form,
/// a missing header, or anything that is not a non-negative integer gives
/// `None`, and the caller falls back to [`DEFAULT_RETRY_WAIT`]. A value of 0
/// gives [`MIN_RETRY_WAIT`] rather than a tight retry loop.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let secs: u64 = value.trim().parse().ok()?;
    if secs == 0 {
        return Some(MIN_RETRY_WAIT);
    }
    Some(Duration::from_secs(secs.min(MAX_RETRY_WAIT_SECS)))
}

/// Decodes a response body: gunzip when the header said so, JSON otherwise.
///
/// An unknown `Content-Encoding` is refused rather than parsed as JSON, which
/// is the failure `#173` was about in the other direction -- an encoded body
/// reaching a reader that did not decode it and being reported as corrupt
/// JSON instead of as the encoding problem it is.
fn decode_body(
    name: &str,
    bytes: &[u8],
    encoding: Option<&str>,
) -> Result<Value, RegistryClientError> {
    let plain: Vec<u8> = match encoding {
        None | Some("") | Some("identity") => bytes.to_vec(),
        Some("gzip") | Some("x-gzip") => {
            use std::io::Read as _;
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(bytes)
                .read_to_end(&mut out)
                .map_err(|e| RegistryClientError::Decode {
                    name: name.to_owned(),
                    reason: format!("the response is marked gzip but does not gunzip: {e}"),
                })?;
            out
        }
        Some(other) => {
            return Err(RegistryClientError::Decode {
                name: name.to_owned(),
                reason: format!(
                    "the registry sent content-encoding {other:?}, which oam does not decode"
                ),
            });
        }
    };
    serde_json::from_slice(&plain).map_err(|e| RegistryClientError::Decode {
        name: name.to_owned(),
        reason: format!("the response is not a JSON package document: {e}"),
    })
}

/// Whether an unsuccessful status is worth retrying: everything that is not a
/// client error, plus 408 and 429 (which ask the client to come back). A
/// 401/403/404 is the registry's final word.
fn status_is_transient(status: reqwest::StatusCode) -> bool {
    !status.is_client_error()
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

/// A package name as a registry URL path segment: npm escapes the scope's
/// `/` as `%2f` and leaves the `@` alone, so `@types/node` becomes
/// `@types%2fnode`. The name goes through the crate's one package-name rule
/// ([`crate::spec::validate_name`], install validity -- the same bar the
/// resolver and `.npmrc`-driven commands apply), so a legacy name like `a*b`
/// is requested as npm requests it while a name that would change the URL's
/// meaning (`?`, `#`, space, extra `/`) is refused. The path form itself is
/// [`crate::spec::registry_path`], not a second escaping rule.
fn escape_name(name: &str) -> Result<String, RegistryClientError> {
    let validation = crate::spec::validate_name(name);
    if !validation.valid_for_install() {
        let reason = validation
            .errors()
            .first()
            .map(|problem| problem.to_string())
            .unwrap_or_else(|| "not a valid package name".to_owned());
        return Err(RegistryClientError::BadPackageName {
            name: format!("{name} ({reason})"),
        });
    }
    Ok(crate::spec::registry_path(name))
}

/// A [`crate::resolve::ManifestSource`] over a registry: the production seam
/// between the resolver and the network.
///
/// Lives here rather than in either caller because both need it and neither
/// should own it: `oam install` (resolving a lockfile that is missing or
/// drifted) and `oam add` (resolving a spec the user typed) must fetch through
/// the same path, or the two commands could pick different versions for the
/// same range.
///
/// One packument per package, cached: a resolver asks for a name once per edge
/// that references it, and re-fetching would be a request per edge.
pub struct ClientSource<'a> {
    registry: &'a Registry,
    runtime: &'a tokio::runtime::Runtime,
    retries: usize,
    cache: BTreeMap<String, Value>,
}

impl<'a> ClientSource<'a> {
    /// A source fetching through `registry`, driven by `runtime`.
    ///
    /// `runtime` must be a dedicated runtime driven synchronously (as
    /// [`Registry::packument`] is): building a source inside an async tokio
    /// context is fine, but CALLING it there panics in `block_on`.
    pub fn new(
        registry: &'a Registry,
        runtime: &'a tokio::runtime::Runtime,
        retries: usize,
    ) -> ClientSource<'a> {
        ClientSource {
            registry,
            runtime,
            retries,
            cache: BTreeMap::new(),
        }
    }

    /// How many distinct packuments were fetched (not served from the cache).
    pub fn fetches(&self) -> usize {
        self.cache.len()
    }
}

impl crate::resolve::ManifestSource for ClientSource<'_> {
    fn packument(&mut self, name: &str) -> Result<Value, crate::resolve::ResolveError> {
        if let Some(hit) = self.cache.get(name) {
            return Ok(hit.clone());
        }
        let packument = self
            .registry
            .packument(self.runtime, name, self.retries)
            .map_err(|e| crate::resolve::ResolveError::Source {
                name: name.to_owned(),
                reason: e.to_string(),
            })?;
        self.cache.insert(name.to_owned(), packument.clone());
        Ok(packument)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A client for tests that never touch the network.
    ///
    /// The workspace's reqwest is `rustls-no-provider`, so building a client
    /// panics until a process-wide provider is installed. Production gets one
    /// from `oam_loader::install::http_client_builder` (the client is
    /// injected, never built here); a test has to install the same ring
    /// provider itself. `install_default` errors once one is installed, which
    /// is fine -- the parallel tests race to install the same provider. The
    /// proxy is off so an environment proxy cannot change what is built.
    fn client() -> reqwest::Client {
        let _ = rustls::crypto::ring::default_provider().install_default();
        reqwest::ClientBuilder::new()
            .no_proxy()
            .build()
            .expect("a client")
    }

    #[test]
    fn escaping_matches_npms_registry_paths() {
        assert_eq!(escape_name("lodash").unwrap(), "lodash");
        assert_eq!(escape_name("@types/node").unwrap(), "@types%2fnode");
        assert_eq!(escape_name("JSONStream").unwrap(), "JSONStream");
        assert_eq!(escape_name("some-pkg.js").unwrap(), "some-pkg.js");
        // npm allows these in a name; they are safe in a path segment.
        assert_eq!(escape_name("a~b!c'd(e)").unwrap(), "a~b!c'd(e)");
    }

    #[test]
    fn a_name_that_would_change_the_url_is_refused() {
        for bad in [
            "", "a/b", "@scope", "@/name", "@scope/", "a b", "a?b", "a#b", "a%b", "a&b", "a=b",
            "a+b", "a,b", "a;b", "a:b", "a@b", "a[b]", "a{b}", "a|b", "a\\b", "a\"b", "a<b", "a>b",
            "a^b", "a`b", "a$b",
        ] {
            assert!(
                escape_name(bad).is_err(),
                "{bad:?} must be refused rather than put in a URL path"
            );
        }
    }

    #[test]
    fn a_registry_url_must_be_absolute() {
        for bad in [
            "",
            "registry.npmjs.org",
            "//host/x",
            "ftp://host",
            "file:///tmp",
        ] {
            match Registry::new(Some(bad), client()) {
                Err(RegistryClientError::BadRegistryUrl { .. }) => {}
                Err(other) => panic!("{bad:?} must be refused, got the wrong error: {other}"),
                // `Registry` is deliberately not `Debug` (it holds a client),
                // so the success case names the failure instead of printing it.
                Ok(_) => panic!("{bad:?} must be refused, but it was accepted"),
            }
        }
        // Trailing slashes are normalized away, so the packument URL has one.
        let registry = Registry::new(Some("https://registry.example.test/"), client()).unwrap();
        assert_eq!(registry.base(), "https://registry.example.test");
        assert_eq!(
            registry.packument_url("lodash").unwrap(),
            "https://registry.example.test/lodash"
        );
        assert_eq!(
            registry.packument_url("@acme/cli").unwrap(),
            "https://registry.example.test/@acme%2fcli"
        );
        // The default is npm's own registry.
        let default = Registry::new(None, client()).unwrap();
        assert_eq!(default.base(), DEFAULT_REGISTRY);
    }

    #[test]
    fn decoding_follows_the_content_encoding_header() {
        let doc = json!({"name": "demo", "versions": {}});
        let plain = serde_json::to_vec(&doc).unwrap();

        // Identity (and an absent header) parse directly.
        assert_eq!(decode_body("demo", &plain, None).unwrap(), doc);
        assert_eq!(decode_body("demo", &plain, Some("identity")).unwrap(), doc);

        // gzip is decoded when the header says so.
        use flate2::write::GzEncoder;
        use std::io::Write as _;
        let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&plain).unwrap();
        let gz = encoder.finish().unwrap();
        assert_eq!(decode_body("demo", &gz, Some("gzip")).unwrap(), doc);

        // A body that merely LOOKS like gzip is not decoded when the header
        // does not claim it: guessing from bytes is how a corrupt response
        // becomes a confusing error.
        assert_eq!(decode_body("demo", &plain, Some("identity")).unwrap(), doc);

        // A header that claims gzip and is not: an error, not a pass-through.
        assert!(decode_body("demo", &plain, Some("gzip")).is_err());

        // An encoding oam does not decode is refused by name rather than
        // handed to the JSON parser.
        match decode_body("demo", &plain, Some("br")) {
            Err(RegistryClientError::Decode { reason, .. }) => {
                assert!(reason.contains("br"), "{reason}");
            }
            other => panic!("expected a Decode refusal for br, got {other:?}"),
        }

        // Not JSON at all.
        assert!(decode_body("demo", b"<html>", None).is_err());
    }

    /// The registry URL rule is the `.npmrc` one: a short host (`http://a`)
    /// is accepted, a hostless URL and a query/fragment are refused.
    #[test]
    fn registry_new_uses_the_shared_url_rule() {
        assert!(Registry::new(Some("http://a"), client()).is_ok());
        for bad in ["https:///x", "https://h?x=1", "https://h#f"] {
            match Registry::new(Some(bad), client()) {
                Err(RegistryClientError::BadRegistryUrl { url, .. }) => assert_eq!(url, bad),
                Err(other) => panic!("{bad:?} must be a BadRegistryUrl, got {other}"),
                Ok(_) => panic!("{bad:?} must be refused"),
            }
        }
    }

    /// `Retry-After` is honoured as whole seconds, capped at 30 s; a
    /// zero-second value has a small floor rather than a hot loop; a date, a
    /// non-number, or an absent header falls back (returns `None`).
    #[test]
    fn retry_after_reads_whole_seconds_and_caps() {
        use reqwest::header::HeaderMap;
        let header = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(
                reqwest::header::RETRY_AFTER,
                reqwest::header::HeaderValue::from_str(value).unwrap(),
            );
            headers
        };
        assert_eq!(retry_after(&header("2")), Some(Duration::from_secs(2)));
        assert_eq!(retry_after(&header("120")), Some(Duration::from_secs(30)));
        assert_eq!(retry_after(&header("0")), Some(MIN_RETRY_WAIT));
        assert_eq!(retry_after(&header("abc")), None);
        assert_eq!(retry_after(&header("Wed, 21 Oct 2015 07:28:00 GMT")), None);
        assert_eq!(retry_after(&HeaderMap::new()), None);
        assert_eq!(retry_after(&header("-5")), None);
    }

    /// `escape_name` follows the crate's one name rule: a legacy name npm
    /// allows (`a*b`, `*`) is requested as npm requests it, and the path is
    /// `spec::registry_path`.
    #[test]
    fn escape_name_accepts_legacy_names() {
        assert_eq!(escape_name("a*b").unwrap(), "a*b");
        assert!(escape_name("*").is_ok());
        assert_eq!(escape_name("@types/node").unwrap(), "@types%2fnode");
    }

    #[test]
    fn transient_statuses_are_the_ones_worth_retrying() {
        use reqwest::StatusCode;
        for status in [
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            assert!(status_is_transient(status), "{status} should retry");
        }
        for status in [
            StatusCode::NOT_FOUND,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::BAD_REQUEST,
        ] {
            assert!(!status_is_transient(status), "{status} is final");
        }
    }

    #[test]
    fn the_accept_header_is_npms_corgi_string() {
        // Pinned deliberately: this string is a compatibility surface, and a
        // typo in the media type silently downgrades every fetch to full JSON.
        assert_eq!(
            PACKUMENT_ACCEPT,
            "application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8, */*"
        );
        assert!(PACKUMENT_ACCEPT.starts_with(ABBREVIATED_TYPE));
    }

    /// `with_credential` attaches a credential ONLY when it is scoped to this
    /// registry's own base, and DROPS it otherwise.
    ///
    /// The DROP branch is the security-relevant one, and the live test does
    /// not reach it: `crates/oam_pkg/tests/registry_live.rs` proves a matching
    /// token is sent, but nothing proves a NON-matching one is withheld. The
    /// remaining risk is a caller wiring the wrong pair -- `Registry::new` on a
    /// public URL with `npmrc.credential_for` of a private host -- and this
    /// method is the last check before a token reaches the wire.
    #[test]
    fn with_credential_only_keeps_a_credential_scoped_to_the_base() {
        // A token scoped to the registry's own host: attached.
        let npmrc = crate::npmrc::Npmrc::parse(
            "//private.example.test/:_authToken=private-token\n",
            &|_| None,
        )
        .expect("parse");
        let private = "https://private.example.test";
        let credential = npmrc.credential_for(private);
        assert!(credential.is_some(), "the token is scoped to this base");
        let registry = Registry::new(Some(private), client())
            .expect("a registry")
            .with_credential(credential);
        assert!(
            registry.has_credential(),
            "a credential for this base must be kept"
        );

        // The SAME credential handed to a registry on another host: dropped,
        // so nothing can send the private token to a public registry.
        let public = "https://registry.npmjs.org";
        let registry = Registry::new(Some(public), client())
            .expect("a registry")
            .with_credential(npmrc.credential_for(private));
        assert!(
            !registry.has_credential(),
            "a credential scoped to another host must NOT attach to {public}"
        );

        // And `None` is the ordinary no-credential path, not a panic.
        let registry = Registry::new(Some(public), client())
            .expect("a registry")
            .with_credential(None);
        assert!(!registry.has_credential());
    }
}
