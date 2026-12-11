//! `pick` against a live registry, not a hand-written JSON blob.
//!
//! The unit tests in `pick.rs` build packuments by hand, which proves the
//! algorithm against the shape this crate *believes* a registry serves. This
//! test asks a real server for a real packument and picks from the response,
//! so a divergence between the wire format and the parser fails here rather
//! than in a user's project. It also gives `oam_test_registry` its first
//! reader outside its own suite.
//!
//! No HTTP client dependency: the request is a raw `TcpStream` write, as
//! `oam_test_registry/tests/registry.rs` does, and the response is split on
//! the header terminator. The crate is `#![forbid(unsafe_code)]` and its
//! dependencies are the workspace's; a dev-dependency on reqwest would drag
//! a TLS stack into a test that talks to loopback.

use std::io::{Read, Write};
use std::net::TcpStream;

use oam_pkg::pick::{EngineEnv, PickError, pick};
use oam_test_registry::{Behaviors, PackageVersion, Registry, Route, Universe};

/// One GET over a fresh loopback connection, returning the body as text.
fn get(url: &str, path: &str, headers: &[(&str, &str)]) -> (u16, String) {
    let host = url
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_owned();
    let mut stream = TcpStream::connect(&host).expect("connect to the registry");
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).expect("write request");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read reply");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .expect("a complete reply has a header terminator");
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("a status line");
    (status, body.to_owned())
}

/// The install-v1 media type: what a resolver asks for, and the shape the
/// resolver must therefore read.
const ABBREVIATED: &str = "application/vnd.npm.install-v1+json";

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

/// A real packument, fetched and picked from: the tag path, the range path
/// and the scoped-name path, against the install-v1 response a resolver gets.
#[test]
fn pick_reads_a_packument_a_registry_actually_serves() {
    let registry = Registry::start_with(universe(), Behaviors::new()).expect("start registry");
    let base = registry.url();

    let (status, body) = get(&base, "/left-pad", &[("Accept", ABBREVIATED)]);
    assert_eq!(status, 200, "the registry serves a packument: {body}");
    let packument: serde_json::Value = serde_json::from_str(&body).expect("a JSON packument");

    // The wire shape is what the parser expects: `versions` keyed by version
    // text, and `dist-tags` carrying `latest`.
    assert!(
        packument
            .get("versions")
            .and_then(|v| v.as_object())
            .is_some(),
        "a packument has a versions object: {body}"
    );
    assert_eq!(
        packument
            .get("dist-tags")
            .and_then(|t| t.get("latest"))
            .and_then(|v| v.as_str()),
        Some("1.3.0"),
        "the highest published version is `latest`"
    );

    // An empty spec is the `latest` tag.
    let picked = pick("left-pad", &packument, "", None, &EngineEnv::none()).expect("latest");
    assert_eq!(picked.version, "1.3.0");
    assert!(picked.from_default_tag);

    // A range picks the highest satisfying version.
    let picked = pick("left-pad", &packument, "^1.2.0", None, &EngineEnv::none()).expect("range");
    assert_eq!(picked.version, "1.3.0");

    // An exact version is exact.
    let picked = pick("left-pad", &packument, "1.2.0", None, &EngineEnv::none()).expect("exact");
    assert_eq!(picked.version, "1.2.0");
    // 1.2.0 was published with no dependencies, and none appear from nowhere.
    assert_eq!(
        picked.manifest.get("dependencies"),
        None,
        "1.2.0 declares no dependencies: {}",
        picked.manifest
    );

    // The dependencies the picked manifest carries are the registry's, which
    // is what the resolver places: 1.3.0 depends on ms.
    let picked = pick("left-pad", &packument, "1.3.0", None, &EngineEnv::none()).expect("exact");
    assert_eq!(picked.version, "1.3.0");
    assert_eq!(
        picked
            .manifest
            .get("dependencies")
            .and_then(|d| d.get("ms"))
            .and_then(|v| v.as_str()),
        Some("^2.0.0"),
        "the picked manifest carries its dependencies: {}",
        picked.manifest
    );

    // A version that does not exist is a NoMatch, not a panic.
    match pick("left-pad", &packument, "9.9.9", None, &EngineEnv::none()) {
        Err(PickError::NoMatch { .. }) => {}
        other => panic!("expected NoMatch for an absent version, got {other:?}"),
    }
}

/// A scoped package is served under an escaped path, and the packument's own
/// `name` is the scoped name -- so the caller's name and the document's agree.
#[test]
fn pick_reads_a_scoped_packument() {
    let registry = Registry::start_with(universe(), Behaviors::new()).expect("start registry");
    let (status, body) = get(
        registry.url().as_str(),
        "/@acme%2fcli",
        &[("Accept", ABBREVIATED)],
    );
    assert_eq!(status, 200, "a scoped packument is served: {body}");
    let packument: serde_json::Value = serde_json::from_str(&body).expect("JSON");
    assert_eq!(
        packument.get("name").and_then(|n| n.as_str()),
        Some("@acme/cli")
    );

    let picked = pick("@acme/cli", &packument, "*", None, &EngineEnv::none()).expect("scoped pick");
    assert_eq!(picked.version, "2.0.0");
    // The engine field survives into the picked manifest, so the engine check
    // has something to read on a real response.
    assert_eq!(
        picked
            .manifest
            .get("engines")
            .and_then(|e| e.get("node"))
            .and_then(|v| v.as_str()),
        Some(">=18")
    );
}

/// The engine check reads a real `engines` field, and a version it rejects
/// still installs -- the check orders the sort, it does not filter.
#[test]
fn the_engine_check_reads_a_real_engines_field() {
    let registry = Registry::start_with(universe(), Behaviors::new()).expect("start registry");
    let (_, body) = get(
        registry.url().as_str(),
        "/@acme%2fcli",
        &[("Accept", ABBREVIATED)],
    );
    let packument: serde_json::Value = serde_json::from_str(&body).expect("JSON");

    // oam claims a node this package accepts.
    let env = EngineEnv::node("v26.13.1");
    assert!(env.accepts(&packument["versions"]["2.0.0"]));
    let picked = pick("@acme/cli", &packument, "*", None, &env).expect("accepted");
    assert_eq!(picked.version, "2.0.0");

    // A node the package excludes: still picked, because only one version
    // exists and the check is a preference.
    let env = EngineEnv::node("v8.0.0");
    assert!(!env.accepts(&packument["versions"]["2.0.0"]));
    let picked = pick("@acme/cli", &packument, "*", None, &env).expect("still installable");
    assert_eq!(picked.version, "2.0.0");
}

/// A deprecation notice served by the registry is read, and does not stop the
/// version being installed when it is the only one.
#[test]
fn a_deprecated_version_from_the_registry_still_installs() {
    let mut universe = Universe::new();
    universe
        .publish(
            "old",
            PackageVersion::new("1.0.0").deprecated("use new-pkg"),
        )
        .unwrap();
    let registry = Registry::start_with(universe, Behaviors::new()).expect("start registry");
    let (_, body) = get(registry.url().as_str(), "/old", &[("Accept", ABBREVIATED)]);
    let packument: serde_json::Value = serde_json::from_str(&body).expect("JSON");
    assert_eq!(
        packument["versions"]["1.0.0"]
            .get("deprecated")
            .and_then(|d| d.as_str()),
        Some("use new-pkg"),
        "the registry serves the deprecation: {body}"
    );

    let picked = pick("old", &packument, "*", None, &EngineEnv::none()).expect("deprecated pick");
    assert_eq!(picked.version, "1.0.0");
}

/// The full (non-abbreviated) document also parses: it carries more fields,
/// and `pick` must not care which of the two it was handed.
#[test]
fn the_full_packument_parses_too() {
    let registry = Registry::start_with(universe(), Behaviors::new()).expect("start registry");
    let (status, body) = get(
        registry.url().as_str(),
        "/left-pad",
        &[("Accept", "application/json")],
    );
    assert_eq!(status, 200);
    let packument: serde_json::Value = serde_json::from_str(&body).expect("JSON");
    // The full document carries `time`, which the `before` cutoff reads.
    assert!(
        packument.get("time").is_some(),
        "the full document has time: {body}"
    );

    let picked = pick("left-pad", &packument, "^1.2.0", None, &EngineEnv::none()).expect("pick");
    assert_eq!(picked.version, "1.3.0");

    // A cutoff before every publish hides every version, which is a NoMatch
    // rather than a panic.
    match pick(
        "left-pad",
        &packument,
        "^1.2.0",
        Some("1970-01-01T00:00:00Z"),
        &EngineEnv::none(),
    ) {
        Err(PickError::NoMatch { .. }) => {}
        other => panic!("expected NoMatch under a 1970 cutoff, got {other:?}"),
    }
}

/// A gzipped packument is not decoded by this crate (that is the fetcher's
/// job), so the test asserts the request shape a resolver must send instead:
/// asking for the install-v1 type is what keeps the response small.
#[test]
fn the_request_carries_the_install_v1_accept_type() {
    let registry = Registry::start_with(universe(), Behaviors::new()).expect("start registry");
    let (status, _) = get(
        registry.url().as_str(),
        "/left-pad",
        &[("Accept", ABBREVIATED)],
    );
    assert_eq!(status, 200);
    let requests = registry.requests_matching(&Route::Packuments);
    assert_eq!(requests.len(), 1, "one packument request was recorded");
    assert_eq!(requests[0].accept().as_deref(), Some(ABBREVIATED));
    // #173: the installer deliberately sends no accept-encoding, and the
    // resolver's packument fetch is a separate decision. Recording it here
    // documents which one this request made.
    assert_eq!(
        requests[0].accept_encoding(),
        None,
        "this request offered no accept-encoding"
    );
}
