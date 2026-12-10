//! `oam install` against a live registry: the download, and the cache that
//! spares it.
//!
//! The property worth proving here is an ABSENCE -- a second install of the
//! same version puts no tarball request on the wire -- and an absence is
//! exactly what a mock cannot show: a mock records what the test's own wiring
//! calls, not what the real installer does against a real server. So these
//! tests drive `install()` at a genuine HTTP registry over loopback and assert
//! on the server's own request log, which is the only place the download
//! either happened or did not.
//!
//! # Why the work happens in a child process
//!
//! The cache is the reason. [`oam_loader::tarball_cache`] resolves its
//! directory from `OAM_CACHE_DIR` ONCE PER PROCESS, and `oam_loader` is
//! `#![forbid(unsafe_code)]`, so `std::env::set_var` is out of reach: an
//! in-process test cannot point the cache at a directory it owns, and a test
//! that ran against the developer's own cache would be neither isolated nor
//! reproducible. So each round of each test re-execs THIS test binary with
//! `--exact` on its own name and the cache world in the environment. The child
//! role is the first branch of the test body, which is why both tests below
//! open with the same guard.
//!
//! The cache's own store/read logic is covered without a process boundary,
//! through the in-crate seams (`install::tarball_bytes_with`, and
//! `tarball_cache::put_in` / `get_in` in that module's tests). What is left
//! for this file is the wiring end to end: a lockfile, the environment's cache
//! directory, a real fetch and a real extraction.
//!
//! # Why the file is not named `install_*`
//!
//! It was, and Windows refused to launch it: UAC's installer detection marks
//! any unmanifested exe whose name contains `install`, `setup`, `update` or
//! `patch` as needing elevation, so cargo got os error 740 ("The requested
//! operation requires elevation") and the test never ran. The guard in
//! `crates/oam_cli/tests/target_names.rs` keeps every test, bench, example and
//! bin target clear of those words.

use std::path::{Path, PathBuf};
use std::process::Command;

use oam_diagnostics::Diagnostic;
use oam_loader::install::InstallOutcome;
use oam_test_registry::{PackageVersion, Registry, Universe};

/// The fixture: one published package with one file, so a tarball that arrived
/// can be told from one that did not by reading what it extracted.
const NAME: &str = "left-pad";
const VERSION: &str = "1.3.0";
const SOURCE: &str = "module.exports = function leftPad(s) { return s; };\n";

/// The registry both tests install from.
fn universe() -> Universe {
    let mut universe = Universe::new();
    universe
        .publish(NAME, PackageVersion::new(VERSION).file("index.js", SOURCE))
        .expect("publish the fixture");
    universe
}

/// One install, once -- the child role of both tests.
///
/// Everything it needs comes from the environment: the cache world, the
/// tarball URL to install from (the parent's live registry, or a URL nothing
/// listens on) and the integrity to record. The parent drives the rounds, so
/// the two tests differ only in which URLs they ask for.
mod child {
    use super::{NAME, expect_a_clean_install};
    use oam_loader::install::install;
    use std::path::PathBuf;

    /// The cache world this round works in: `<base>/project` is the project
    /// and `<base>/cache` its `OAM_CACHE_DIR`, shared by every round of the
    /// test that started it.
    pub const BASE_ENV: &str = "OAM_INSTALL_LIVE_TEST_BASE";
    /// The tarball URL this round's lockfile points at.
    pub const URL_ENV: &str = "OAM_INSTALL_LIVE_TEST_URL";
    /// The `integrity` the lockfile records: the cache is keyed by it, so the
    /// parent's registry and this child must spell it identically.
    pub const INTEGRITY_ENV: &str = "OAM_INSTALL_LIVE_TEST_INTEGRITY";

    /// Whether this process is the child role. Set by [`super::run_round`],
    /// never by a human, so a plain `cargo test` run is always the outer role.
    pub fn is_child() -> bool {
        std::env::var_os(BASE_ENV).is_some()
    }

    /// The one install this round performs, into `<base>/project`.
    pub fn install_once() {
        let base = PathBuf::from(required(BASE_ENV));
        let url = required(URL_ENV);
        let integrity = required(INTEGRITY_ENV);
        let project = base.join("project");
        std::fs::create_dir_all(&project).expect("the project directory");

        std::fs::write(
            project.join("package-lock.json"),
            super::lockfile(&url, &integrity),
        )
        .expect("write the lockfile");
        expect_a_clean_install(install(&project, true, false), "the install");

        // The package landed, so a round that reported success really did
        // produce the tree the next round has to work from or ignore.
        assert!(
            project
                .join("node_modules")
                .join(NAME)
                .join("index.js")
                .is_file(),
            "the install extracted {NAME} into {}",
            project.display()
        );
    }

    fn required(key: &str) -> String {
        std::env::var(key).unwrap_or_else(|_| panic!("the outer role must set {key}"))
    }
}

/// The same version, installed twice: the tarball is downloaded once.
///
/// The server counts tarball requests, so this is the cache's promise measured
/// on a real socket. The installed tree is deleted between the rounds (the
/// cache directory is not), so the second round has to put the package back:
/// without the cache it would have to fetch, and the count would be 2. A unit
/// test over the cache cannot reach this -- that would prove the cache stores
/// and verifies bytes, while the question here is whether `install()` CONSULTS
/// it, and a store the installer never reads is a cache that does nothing.
#[test]
fn a_second_install_of_the_same_version_fetches_nothing() {
    if child::is_child() {
        child::install_once();
        return;
    }

    let registry = Registry::start(universe()).expect("start the fake registry");
    let integrity = integrity_of(&registry);
    let live = registry.tarball_url(NAME, VERSION);
    let base = fresh_dir("second-install");

    run_round(
        "a_second_install_of_the_same_version_fetches_nothing",
        &base,
        &live,
        &integrity,
    );
    assert_eq!(
        registry.tarball_fetches(NAME, VERSION),
        1,
        "the first round fetches once"
    );

    // The cache directory stays; only the installed tree goes.
    std::fs::remove_dir_all(base.join("project").join("node_modules"))
        .expect("remove the installed tree");
    run_round(
        "a_second_install_of_the_same_version_fetches_nothing",
        &base,
        &live,
        &integrity,
    );

    assert_eq!(
        registry.tarball_fetches(NAME, VERSION),
        1,
        "two installs of one version, still one tarball request: the cache served the second"
    );
    assert_installed(&base.join("project"));
    assert_eq!(
        cached_entries(&base),
        1,
        "and the entry the second round was served from is the one on disk"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// A cached tarball installs with nothing listening at its `resolved` URL.
///
/// Stronger than counting requests: the second round's lockfile points at a
/// dead loopback port, so an install that consulted the network at all would
/// fail rather than quietly succeed. That is the claim the cache is FOR -- an
/// install of bytes already held needs neither the network nor the registry
/// that served them -- and the obvious weaker version, the same live URL in
/// both rounds, cannot distinguish a cache hit from a re-download that
/// happened to succeed.
#[test]
fn a_cached_tarball_installs_with_the_registry_gone() {
    if child::is_child() {
        child::install_once();
        return;
    }

    let registry = Registry::start(universe()).expect("start the fake registry");
    let integrity = integrity_of(&registry);
    let live = registry.tarball_url(NAME, VERSION);
    let dead = dead_loopback_url();
    let base = fresh_dir("registry-gone");

    // Round one: the registry is live, so this is the download that fills the
    // cache. The child asserts it really installed, so the cache round two
    // reads is holding bytes that came off this server.
    run_round(
        "a_cached_tarball_installs_with_the_registry_gone",
        &base,
        &live,
        &integrity,
    );
    assert_eq!(registry.tarball_fetches(NAME, VERSION), 1);
    std::fs::remove_dir_all(base.join("project").join("node_modules"))
        .expect("remove the installed tree");

    // Round two: the URL nothing listens on.
    run_round(
        "a_cached_tarball_installs_with_the_registry_gone",
        &base,
        &dead,
        &integrity,
    );

    assert_eq!(
        registry.tarball_fetches(NAME, VERSION),
        1,
        "the second round asked nobody anything: the dead URL was never contacted"
    );
    assert_installed(&base.join("project"));

    let _ = std::fs::remove_dir_all(&base);
}

// ── The child process ───────────────────────────────────────────────────

/// Run one round: this test binary again, on `test_name` alone, with the cache
/// world and this round's tarball URL in its environment.
///
/// `env!("CARGO_BIN_EXE_oam")` is not available to this crate's tests --
/// `oam_loader` declares no binary, and cargo sets that variable only for a
/// package that does -- and pointing the tests at an installed `oam` would
/// test whatever binary the machine happens to have. Re-executing this test
/// binary keeps the child's setup and the parent's in one file, so the fixture
/// cannot drift between them.
fn run_round(test_name: &str, base: &Path, url: &str, integrity: &str) {
    let exe = std::env::current_exe().expect("this test binary's path");
    let mut command = Command::new(exe);
    command
        .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
        .env(child::BASE_ENV, base)
        .env(child::URL_ENV, url)
        .env(child::INTEGRITY_ENV, integrity)
        .env("OAM_CACHE_DIR", base.join("cache"));
    // The host's environment must not change where a request goes or whether
    // the cache is used at all. A proxy exported here would stand between the
    // child and a loopback registry (the installer's client is built without
    // `no_proxy()`, deliberately: see `install::http_client_builder`), and
    // `OAM_TARBALL_CACHE=0` would turn off the cache under test.
    for name in AMBIENT_ENV {
        command.env_remove(name);
    }
    let out = command.output().expect("the child test binary runs");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        // "1 passed": a filter that matches nothing also exits 0, so the
        // child's exit status alone would not say it ran the round at all.
        out.status.success() && stdout.contains("1 passed"),
        "a round of {test_name} failed\nstatus: {}\nstdout: {stdout}\nstderr: {stderr}",
        out.status
    );
}

/// Variables the tests above assume nothing about: the proxy set (both cases)
/// and the switch that would turn the cache under test off.
const AMBIENT_ENV: [&str; 9] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "OAM_TARBALL_CACHE",
];

/// The URL for a round that must reach nobody: a free loopback port, released
/// again. Nothing is listening there, so a connection attempt is refused
/// rather than answered -- which is what turns "the cache was consulted" into
/// "the network was not".
fn dead_loopback_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free loopback port");
    let port = listener.local_addr().expect("the bound address").port();
    drop(listener);
    format!("http://127.0.0.1:{port}/{NAME}/-/{NAME}-{VERSION}.tgz")
}

// ── Harness ─────────────────────────────────────────────────────────────

/// The `integrity` the fixture's tarball hashes to: the lockfile field the
/// cache is keyed by, taken from the registry rather than recomputed here, so
/// the two cannot disagree.
fn integrity_of(registry: &Registry) -> String {
    registry
        .integrity(NAME, VERSION)
        .expect("the published version has an integrity")
}

/// The `package-lock.json` every round writes: one entry, its tarball at
/// `resolved` and its bytes named by `integrity`.
fn lockfile(resolved: &str, integrity: &str) -> String {
    let document = serde_json::json!({
        "name": "cache-fixture",
        "version": "1.0.0",
        "lockfileVersion": 3,
        "packages": {
            "": {"name": "cache-fixture", "version": "1.0.0", "dependencies": {NAME: VERSION}},
            format!("node_modules/{NAME}"): {
                "version": VERSION,
                "resolved": resolved,
                "integrity": integrity,
            },
        },
    });
    format!("{document:#}\n")
}

/// The last round really landed the published bytes (read in the parent, from
/// what the child left behind).
fn assert_installed(project: &Path) {
    let pkg = project.join("node_modules").join(NAME);
    let index = std::fs::read_to_string(pkg.join("index.js")).expect("the extracted index.js");
    assert_eq!(index, SOURCE, "the installed file is what was published");
    let manifest =
        std::fs::read_to_string(pkg.join("package.json")).expect("the extracted package.json");
    assert!(
        manifest.contains(VERSION),
        "the installed manifest names the version: {manifest}"
    );
}

/// How many entries the cache directory holds -- one per stored tarball, and
/// none for the `.tmp` siblings a store would leave behind if it were
/// interrupted.
fn cached_entries(base: &Path) -> usize {
    let dir = base.join("cache").join("tarballs");
    std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .flatten()
        .filter(|entry| {
            !entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.contains(".tmp-"))
        })
        .count()
}

/// An install that ran to completion with no diagnostic at all. Anything else
/// -- a refusal, a partial outcome, even a warning -- is a failure here: one
/// well-formed package from a live registry has nothing to warn about, and a
/// warning would mean the scenario drifted from what the test claims.
fn expect_a_clean_install(outcome: Result<InstallOutcome, Vec<Diagnostic>>, what: &str) {
    let describe = |errors: &[Diagnostic]| {
        errors
            .iter()
            .map(|d| format!("{} ({:?}): {}", d.code, d.severity, d.message))
            .collect::<Vec<_>>()
            .join("; ")
    };
    match outcome {
        Ok(InstallOutcome::Complete(_)) => {}
        Ok(InstallOutcome::Partial {
            installed, errors, ..
        }) => panic!(
            "{what}: installed {installed} package(s) with {} diagnostic(s): {}",
            errors.len(),
            describe(&errors)
        ),
        Err(errors) => panic!("{what}: did not start: {}", describe(&errors)),
    }
}

/// A fresh, empty directory under the system temp dir, holding one test's
/// project and cache world.
fn fresh_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "oam-install-live-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the scratch directory");
    dir
}
