//! The registry client against a live registry, including the parts that only
//! show up on the wire.
//!
//! `registry.rs`'s unit tests cover URL escaping, gzip decoding and the
//! status policy in isolation. This test drives the real client against
//! `oam_test_registry` over loopback, so the pieces are checked together:
//! the request headers a registry actually sees, a gzip-encoded response
//! actually decoded, the corgi-404 fallback actually retried, and a real
//! packument actually parsed.
//!
//! It also proves the injected-client contract from the other side: the client
//! is built here, in the test, and handed in -- so nothing in this crate
//! builds its own HTTP client. The real wiring (the installer's builder, with
//! its ring provider and timeouts) lives in `oam_cli`, which is the only crate
//! that can depend on both.

use oam_pkg::pick::{EngineEnv, pick};
use oam_pkg::registry::{ABBREVIATED_TYPE, PACKUMENT_ACCEPT, Registry, RegistryClientError};
use oam_test_registry::{
    Behaviors, Fault, PackageVersion, Registry as FakeRegistry, Route, Universe,
};

/// A client for the loopback server, built in the test rather than taken from
/// the installer.
///
/// Deliberately NOT `oam_loader::install::http_client_builder`: `oam_loader`
/// does not depend on `oam_pkg` today, and a dev-dependency the other way
/// would turn into a real cycle as soon as the resolver work lands in
/// `oam_loader` (which the plan calls for). The proxy is off so a proxy in the
/// environment cannot stand between this test and its loopback server.
fn client() -> reqwest::Client {
    // The workspace builds reqwest with `rustls-no-provider`; production installs
    // ring in `oam_loader::install::http_client_builder`. Tests race to install
    // it, so a second install's error is expected and ignored.
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::ClientBuilder::new()
        .no_proxy()
        .build()
        .expect("build a client")
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build a runtime")
}

fn universe() -> Universe {
    let mut universe = Universe::new();
    universe
        .publish(
            "left-pad",
            PackageVersion::new("1.2.0")
                .license("WTFPL")
                .file("index.js", "1"),
        )
        .unwrap()
        .publish(
            "left-pad",
            PackageVersion::new("1.3.0")
                .license("WTFPL")
                .file("index.js", "2")
                .dependency("ms", "^2.0.0"),
        )
        .unwrap()
        .publish(
            "@acme/cli",
            PackageVersion::new("2.0.0")
                .license("MIT")
                .bin("acme", "bin/acme.js")
                .engine("node", ">=18"),
        )
        .unwrap();
    universe
}

/// A packument fetched over HTTP, parsed, and picked from: the whole
/// `oam add` read path minus placement.
#[test]
fn a_packument_is_fetched_and_picked_from() {
    let fake = FakeRegistry::start(universe()).expect("start the registry");
    let registry = Registry::new(Some(&fake.url()), client()).expect("a registry");
    let rt = runtime();

    let packument = registry
        .packument(&rt, "left-pad", 2)
        .expect("fetch left-pad");
    assert_eq!(
        packument.get("name").and_then(|n| n.as_str()),
        Some("left-pad"),
        "the document names the package"
    );

    // The request asked for the abbreviated document, which is what makes the
    // response small -- asserted from the server's own log, not assumed.
    let requests = fake.requests_matching(&Route::Packuments);
    assert_eq!(requests.len(), 1, "one packument request");
    assert_eq!(
        requests[0].accept().as_deref(),
        Some(PACKUMENT_ACCEPT),
        "the request carries npm's corgi Accept string"
    );

    // Pick from what came back over the wire.
    let picked =
        pick("left-pad", &packument, "^1.2.0", None, &EngineEnv::none()).expect("pick a version");
    assert_eq!(picked.version, "1.3.0");
    assert_eq!(
        picked
            .manifest
            .get("dependencies")
            .and_then(|d| d.get("ms"))
            .and_then(|v| v.as_str()),
        Some("^2.0.0"),
        "the picked manifest carries its dependencies"
    );
}

/// A scoped package: the URL path is escaped, and the document that comes
/// back is the scoped one.
#[test]
fn a_scoped_package_is_fetched_through_the_escaped_path() {
    let fake = FakeRegistry::start(universe()).expect("start the registry");
    let registry = Registry::new(Some(&fake.url()), client()).expect("a registry");
    let rt = runtime();

    assert_eq!(
        registry.packument_url("@acme/cli").unwrap(),
        format!("{}/@acme%2fcli", fake.url()),
        "the scope slash is escaped"
    );
    let packument = registry
        .packument(&rt, "@acme/cli", 2)
        .expect("fetch @acme/cli");
    assert_eq!(
        packument.get("name").and_then(|n| n.as_str()),
        Some("@acme/cli")
    );
    let picked = pick("@acme/cli", &packument, "*", None, &EngineEnv::none()).expect("pick");
    assert_eq!(picked.version, "2.0.0");
}

/// A gzip-encoded packument is offered, received and decoded. This is the
/// half of `#173` that a packument is allowed to use -- the header is set per
/// request and the body is decoded per request, so an encoded body can never
/// reach a reader that did not ask for one.
#[test]
fn a_gzip_encoded_packument_is_decoded() {
    let fake = FakeRegistry::start_with(universe(), Behaviors::new().gzip(Route::Packuments))
        .expect("start the registry");
    let registry = Registry::new(Some(&fake.url()), client()).expect("a registry");
    let rt = runtime();

    let packument = registry
        .packument(&rt, "left-pad", 2)
        .expect("fetch through gzip");
    assert_eq!(
        packument.get("name").and_then(|n| n.as_str()),
        Some("left-pad")
    );
    assert!(
        packument
            .get("versions")
            .and_then(|v| v.as_object())
            .is_some(),
        "the decoded document is the real packument: {packument}"
    );

    // The server only encodes when the request offers gzip, so the response
    // being encoded is itself proof the header was sent.
    let requests = fake.requests_matching(&Route::Packuments);
    assert_eq!(
        requests[0].accept_encoding().as_deref(),
        Some("gzip"),
        "the request offered gzip"
    );
}

/// A 404 is a missing package, reported by name and registry -- not a generic
/// HTTP failure, and not retried.
#[test]
fn a_missing_package_is_reported_by_name() {
    let fake = FakeRegistry::start(universe()).expect("start the registry");
    let registry = Registry::new(Some(&fake.url()), client()).expect("a registry");
    let rt = runtime();

    match registry.packument(&rt, "not-a-real-package", 2) {
        Err(RegistryClientError::NotFound { name, registry: at }) => {
            assert_eq!(name, "not-a-real-package");
            assert_eq!(at, fake.url());
        }
        other => panic!("expected NotFound, got {other:?}"),
    }
    // A 404 is final: the corgi fallback asks once more, and nothing retries
    // beyond that. Two requests, not four.
    let requests = fake.requests_matching(&Route::Packuments);
    assert!(
        requests.len() <= 2,
        "a missing package must not be retried in a loop: {} requests",
        requests.len()
    );
}

/// The corgi-404 fallback: a registry that answers 404 to the install-v1 media
/// type may simply not support it, so the client asks again for full JSON
/// before calling the package missing -- npm's own behaviour.
///
/// A 404 is not a `Fault` (the fake registry has none for it), so this uses a
/// universe that does not carry the package: the first request 404s, and the
/// retry is what this asserts about. Both requests 404, which is exactly the
/// shape of a registry without corgi support being asked for a package that
/// does not exist there -- the client still makes both, and still reports the
/// package as missing.
#[test]
fn a_404_is_asked_once_more_for_full_json_before_being_final() {
    let fake = FakeRegistry::start(universe()).expect("start the registry");
    let registry = Registry::new(Some(&fake.url()), client()).expect("a registry");
    let rt = runtime();

    match registry.packument(&rt, "not-a-real-package", 0) {
        Err(RegistryClientError::NotFound { name, .. }) => {
            assert_eq!(name, "not-a-real-package");
        }
        other => panic!("expected NotFound, got {other:?}"),
    }

    let requests = fake.requests_matching(&Route::Packuments);
    assert_eq!(requests.len(), 2, "one corgi request, one full-JSON retry");
    assert_eq!(
        requests[0].accept().as_deref(),
        Some(PACKUMENT_ACCEPT),
        "the first request asks for corgis"
    );
    assert_eq!(
        requests[1].accept().as_deref(),
        Some("application/json"),
        "the retry asks for full JSON"
    );
}

/// A transient server error is retried; a client error is not.
#[test]
fn a_transient_failure_is_retried_and_a_client_error_is_not() {
    let fake = FakeRegistry::start_with(
        universe(),
        Behaviors::new().inject(Route::packument("left-pad"), Fault::ServerError, 1),
    )
    .expect("start the registry");
    let registry = Registry::new(Some(&fake.url()), client()).expect("a registry");
    let rt = runtime();

    // One injected 500, then success: the retry is what makes this work.
    let packument = registry
        .packument(&rt, "left-pad", 3)
        .expect("a 500 is retried");
    assert_eq!(
        packument.get("name").and_then(|n| n.as_str()),
        Some("left-pad")
    );

    // The same fault with no retries left is reported, and is marked
    // transient so a caller can tell it from a refusal.
    let fake = FakeRegistry::start_with(
        universe(),
        Behaviors::new().inject(Route::packument("left-pad"), Fault::ServerError, 5),
    )
    .expect("start the registry");
    let registry = Registry::new(Some(&fake.url()), client()).expect("a registry");
    match registry.packument(&rt, "left-pad", 0) {
        Err(RegistryClientError::Http { transient, .. }) => {
            assert!(transient, "a 500 is transient");
        }
        other => panic!("expected a transient Http error, got {other:?}"),
    }
}

/// A registry that requires a bearer token answers 401 without one, and the
/// client reports that as a final (non-transient) failure rather than
/// retrying. This is the `.npmrc` gap made visible: there is no way to supply
/// the token yet, so the failure has to be clear.
#[test]
fn an_unauthorized_registry_fails_without_retrying() {
    let fake = FakeRegistry::start_with(
        universe(),
        Behaviors::new().require_token(Route::Packuments, "s3cret"),
    )
    .expect("start the registry");
    let registry = Registry::new(Some(&fake.url()), client()).expect("a registry");
    let rt = runtime();

    match registry.packument(&rt, "left-pad", 3) {
        Err(RegistryClientError::Http { transient, message }) => {
            assert!(!transient, "401 is final: {message}");
            assert!(message.contains("401"), "{message}");
        }
        other => panic!("expected a non-transient Http error, got {other:?}"),
    }
    let requests = fake.requests_matching(&Route::Packuments);
    assert_eq!(
        requests.len(),
        1,
        "a 401 must not be retried, and must not trigger the corgi fallback"
    );
}

/// A dropped connection mid-body is a transport failure, not a panic and not
/// a silently truncated document.
#[test]
fn a_dropped_connection_is_a_transport_failure() {
    let fake = FakeRegistry::start_with(
        universe(),
        Behaviors::new().inject(Route::packument("left-pad"), Fault::DropMidBody, 1),
    )
    .expect("start the registry");
    let registry = Registry::new(Some(&fake.url()), client()).expect("a registry");
    let rt = runtime();

    match registry.packument(&rt, "left-pad", 0) {
        Err(RegistryClientError::Http { .. } | RegistryClientError::Decode { .. }) => {}
        other => panic!("expected a transport or decode failure, got {other:?}"),
    }
}

/// The abbreviated type constant and the Accept string agree, so a caller
/// matching on the media type is not off by a version suffix.
#[test]
fn the_abbreviated_type_is_the_prefix_of_the_accept_header() {
    assert!(PACKUMENT_ACCEPT.starts_with(ABBREVIATED_TYPE));
    assert!(
        PACKUMENT_ACCEPT.contains("application/json"),
        "the full type is offered as a fallback"
    );
}

/// A credential scoped to the registry's host is SENT, and one scoped
/// elsewhere is NOT -- the whole reason `.npmrc` tokens are keyed by URL
/// prefix. Driven over the wire against a registry that requires the token,
/// so this proves the header is really on the request, not just configured.
#[test]
fn a_token_scoped_to_the_host_reaches_the_wire_and_one_scoped_elsewhere_does_not() {
    let token = "s3cret-token";
    let fake = FakeRegistry::start_with(
        universe(),
        Behaviors::new().require_token(Route::Packuments, token),
    )
    .expect("start the registry");
    let rt = runtime();
    let host = fake.url().replace("http://", "");

    // The right token: named for this host, so it is attached and accepted.
    let npmrc = oam_pkg::npmrc::Npmrc::parse(&format!("//{host}/:_authToken={token}\n"), &|_| None)
        .expect("parse the npmrc");
    let credential = npmrc.credential_for(&fake.url());
    assert!(credential.is_some(), "the token is scoped to this host");
    let registry = Registry::new(Some(&fake.url()), client())
        .expect("a registry")
        .with_credential(credential);
    assert!(registry.has_credential());
    let packument = registry
        .packument(&rt, "left-pad", 0)
        .expect("the token is accepted");
    assert_eq!(
        packument.get("name").and_then(|n| n.as_str()),
        Some("left-pad")
    );
    // The fake registry records what it saw, so the header is not assumed.
    let requests = fake.requests_matching(&Route::Packuments);
    assert_eq!(
        requests.last().and_then(|r| r.bearer_token()).as_deref(),
        Some(token),
        "the bearer token reached the server"
    );

    // A token scoped to a DIFFERENT host is not sent here: the request is
    // then rejected, which is the failure the scoping exists to produce
    // instead of a leak.
    let other = oam_pkg::npmrc::Npmrc::parse(
        "//some-other-host.example.test/:_authToken=other-token\n",
        &|_| None,
    )
    .expect("parse the npmrc");
    let registry = Registry::new(Some(&fake.url()), client())
        .expect("a registry")
        .with_credential(other.credential_for(&fake.url()));
    assert!(
        !registry.has_credential(),
        "a token scoped to another host must not attach to this one"
    );
    match registry.packument(&rt, "left-pad", 0) {
        Err(RegistryClientError::Http { .. }) => {}
        other => panic!("a tokenless request to a guarded registry must fail, got {other:?}"),
    }
    let requests = fake.requests_matching(&Route::Packuments);
    assert_eq!(
        requests.last().and_then(|r| r.authorization()),
        None,
        "no Authorization header at all for a foreign-host token"
    );
}

/// A 401 from a registry the caller has no token for is a plain HTTP failure,
/// not a transport retry storm: the status is the registry's final word.
#[test]
fn a_guarded_registry_without_a_token_fails_on_status() {
    let fake = FakeRegistry::start_with(
        universe(),
        Behaviors::new().require_token(Route::Packuments, "needed"),
    )
    .expect("start the registry");
    let registry = Registry::new(Some(&fake.url()), client()).expect("a registry");
    let rt = runtime();
    match registry.packument(&rt, "left-pad", 0) {
        Err(RegistryClientError::Http { transient, .. }) => {
            assert!(
                !transient,
                "401 is not transient; there is nothing to retry"
            );
        }
        other => panic!("expected an HTTP status failure, got {other:?}"),
    }
}

/// A 429 with `Retry-After` is transient like any other retryable status, and
/// the header's whole seconds replace the default 500 ms pause before the
/// retry -- observed as real elapsed time on the wire. The retry is sent with
/// the same `Accept`, gets the normal answer, and the package resolves.
///
/// Only the one-second case is timed here: the 30 s cap on a larger
/// `Retry-After` is covered by `retry_after_reads_whole_seconds_and_caps` in
/// `registry.rs`, and sleeping 30 s in a live test is not worth repeating it.
#[test]
fn a_rate_limited_429_with_retry_after_is_retried_and_succeeds() {
    let fake = FakeRegistry::start_with(
        universe(),
        Behaviors::new().inject(
            Route::packument("left-pad"),
            Fault::RateLimited {
                retry_after_secs: 1,
            },
            1,
        ),
    )
    .expect("start the registry");
    let registry = Registry::new(Some(&fake.url()), client()).expect("a registry");
    let rt = runtime();

    let start = std::time::Instant::now();
    let packument = registry
        .packument(&rt, "left-pad", 2)
        .expect("a 429 is retried");
    let elapsed = start.elapsed();

    assert_eq!(
        packument.get("name").and_then(|n| n.as_str()),
        Some("left-pad")
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(900),
        "the Retry-After: 1 pause was waited out: {elapsed:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "the retry did not hang: {elapsed:?}"
    );

    // Exactly two packument requests: the injected 429 and the retry. A 429 is
    // not a 404, so the corgi fallback never runs.
    let requests = fake.requests_matching(&Route::Packuments);
    assert_eq!(
        requests.len(),
        2,
        "one 429 and one retry: {:?}",
        requests.iter().map(|r| r.status).collect::<Vec<_>>()
    );
    assert_eq!(requests[0].status, 429, "the first request hit the fault");
    assert_eq!(requests[1].status, 200, "the retry got the normal answer");
    assert_eq!(
        requests[0].accept(),
        requests[1].accept(),
        "the retry is sent with the same Accept as the first request"
    );
}

/// A transient failure followed by a final one stops at the final one: the
/// injected 500 is consumed first (faults are taken before the token check),
/// the 500 triggers one default pause, and the 401 on the retry ends the loop
/// at once even with retries left.
#[test]
fn a_final_error_after_a_transient_one_returns_immediately() {
    let fake = FakeRegistry::start_with(
        universe(),
        Behaviors::new()
            .inject(Route::packument("left-pad"), Fault::ServerError, 1)
            .require_token(Route::Packuments, "needed"),
    )
    .expect("start the registry");
    let registry = Registry::new(Some(&fake.url()), client()).expect("a registry");
    let rt = runtime();

    let start = std::time::Instant::now();
    let outcome = registry.packument(&rt, "left-pad", 3);
    let elapsed = start.elapsed();

    match outcome {
        Err(RegistryClientError::Http { transient, message }) => {
            assert!(!transient, "401 is final: {message}");
            assert!(message.contains("401"), "{message}");
        }
        other => panic!("expected a non-transient Http error, got {other:?}"),
    }
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "the 401 returned after one retry, not a retry storm: {elapsed:?}"
    );

    // Exactly two requests: the 500 and the 401. A loop that kept spending its
    // remaining retries on a final status would show more.
    let requests = fake.requests_matching(&Route::Packuments);
    assert_eq!(
        requests.len(),
        2,
        "the 401 ended the loop: {:?}",
        requests.iter().map(|r| r.status).collect::<Vec<_>>()
    );
    assert_eq!(requests[0].status, 500, "the first request hit the fault");
    assert_eq!(requests[1].status, 401, "the retry hit the token check");
}

/// The ETag cache: with a cache dir supplied, the first fetch stores the
/// packument with the validator the registry sent; the second fetch sends
/// `If-None-Match` and gets a `304 Not Modified` -- the stored document is
/// returned without a body. The fake registry only answers 304 when the
/// `ETag` behaviour is on, so a 304 in the log is proof the validator
/// round-tripped.
#[test]
fn a_cached_packument_revalidates_with_if_none_match_and_a_304() {
    let fake = FakeRegistry::start_with(universe(), Behaviors::new().etag(Route::Packuments))
        .expect("start the registry");
    let cache_dir = std::env::temp_dir().join(format!(
        "oam-etag-cache-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let registry = Registry::new(Some(&fake.url()), client())
        .expect("a registry")
        .with_cache_dir(Some(cache_dir.clone()));
    let rt = runtime();

    let first = registry
        .packument(&rt, "left-pad", 0)
        .expect("the first fetch");
    let after_first = fake.requests_matching(&Route::Packuments);
    assert_eq!(after_first.len(), 1, "one fresh request");
    assert_eq!(after_first[0].status, 200, "the first response is a body");
    assert!(
        after_first[0].if_none_match().is_none(),
        "the first request carries no validator"
    );

    let second = registry
        .packument(&rt, "left-pad", 0)
        .expect("the revalidated fetch");
    assert_eq!(second, first, "304 serves the stored packument");
    let after_second = fake.requests_matching(&Route::Packuments);
    assert_eq!(after_second.len(), 2, "the second fetch still asked");
    assert!(
        after_second[1].if_none_match().is_some(),
        "the second request revalidated with If-None-Match"
    );
    assert_eq!(
        after_second[1].status, 304,
        "the registry answered Not Modified"
    );
    let _ = std::fs::remove_dir_all(&cache_dir);
}

/// A registry whose packument changes invalidates the cache: the revalidation
/// `If-None-Match` no longer matches, the registry answers a fresh `200`, and
/// the new document is returned and re-stored under its new validator.
#[test]
fn a_changed_packument_replaces_the_cached_document() {
    let fake = FakeRegistry::start_with(universe(), Behaviors::new().etag(Route::Packuments))
        .expect("start the registry");
    let cache_dir = std::env::temp_dir().join(format!(
        "oam-etag-cache-change-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let registry = Registry::new(Some(&fake.url()), client())
        .expect("a registry")
        .with_cache_dir(Some(cache_dir.clone()));
    let rt = runtime();

    let before = registry.packument(&rt, "left-pad", 0).expect("first");
    // Publish a new version: the packument body (and so its ETag) changes.
    fake.publish(
        "left-pad",
        PackageVersion::new("1.4.0")
            .license("WTFPL")
            .file("index.js", "3"),
    )
    .expect("publish");
    let after = registry.packument(&rt, "left-pad", 0).expect("second");

    assert_ne!(before, after, "the changed packument is returned");
    assert!(
        after.get("versions").and_then(|v| v.get("1.4.0")).is_some(),
        "the new version is in the re-fetched document"
    );
    let requests = fake.requests_matching(&Route::Packuments);
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].status, 200, "the changed document is a body");
    assert!(
        requests[1].if_none_match().is_some(),
        "the old validator was offered"
    );
    let _ = std::fs::remove_dir_all(&cache_dir);
}

/// A registry with a credential is never cached on disk: a cache dir supplied
/// to a credentialed registry is ignored, so a token's documents cannot land
/// in a shared anonymous cache entry.
#[test]
fn a_credentialed_registry_does_not_use_the_packument_cache() {
    let fake = FakeRegistry::start_with(
        universe(),
        Behaviors::new()
            .etag(Route::Packuments)
            .require_token(Route::Packuments, "s3cret"),
    )
    .expect("start the registry");
    let cache_dir = std::env::temp_dir().join(format!(
        "oam-etag-cache-cred-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let npmrc = oam_pkg::npmrc::Npmrc::parse(
        &format!(
            "//{}/:_authToken=s3cret\n",
            fake.url().trim_start_matches("http://")
        ),
        &|_| None,
    )
    .expect("parse npmrc");
    let registry = Registry::new(Some(&fake.url()), client())
        .expect("a registry")
        .with_credential(npmrc.credential_for(&fake.url()))
        .with_cache_dir(Some(cache_dir.clone()));
    assert!(
        registry.has_credential(),
        "the token is scoped to the registry"
    );
    let rt = runtime();

    registry.packument(&rt, "left-pad", 0).expect("first");
    registry.packument(&rt, "left-pad", 0).expect("second");
    let requests = fake.requests_matching(&Route::Packuments);
    assert_eq!(requests.len(), 2, "two fresh requests");
    assert!(
        requests.iter().all(|r| r.status == 200),
        "no 304: the credentialed registry never revalidates from disk"
    );
    assert!(
        !cache_dir.exists()
            || std::fs::read_dir(&cache_dir)
                .ok()
                .map(|mut d| d.next().is_none())
                .unwrap_or(true),
        "no entry was written: {:?}",
        std::fs::read_dir(&cache_dir).ok().map(|d| d.count())
    );
    let _ = std::fs::remove_dir_all(&cache_dir);
}

/// With no cache dir the registry behaves exactly as before: every call is a
/// fresh request with no validator.
#[test]
fn a_registry_without_a_cache_dir_fetches_fresh_every_time() {
    let fake = FakeRegistry::start_with(universe(), Behaviors::new().etag(Route::Packuments))
        .expect("start the registry");
    let registry = Registry::new(Some(&fake.url()), client()).expect("a registry");
    let rt = runtime();
    registry.packument(&rt, "left-pad", 0).expect("first");
    registry.packument(&rt, "left-pad", 0).expect("second");
    let requests = fake.requests_matching(&Route::Packuments);
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| r.if_none_match().is_none()));
    assert!(requests.iter().all(|r| r.status == 200));
}
