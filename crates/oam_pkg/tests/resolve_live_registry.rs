//! The whole `oam add` read path, end to end: registry -> pick -> place ->
//! entry.
//!
//! Each piece has its own tests. This one runs them together against a live
//! `oam_test_registry` over loopback, so a mismatch between what one stage
//! produces and what the next consumes fails here -- the class of bug that
//! unit tests on either side cannot see.
//!
//! What it checks that the pieces alone cannot:
//!
//! * a packument fetched over HTTP is what `resolve` places (the wire shape
//!   and the resolver's field expectations agree);
//! * the keys a resolved tree produces are the keys `entry` writes, and
//!   `LockDoc` accepts every one of them;
//! * a resolved tree's entries, written into a lockfile, round-trip through
//!   the lossless document layer.
//!
//! The source is a small adapter over `oam_pkg::registry::Registry`, so the
//! resolver's `ManifestSource` seam is exercised the way `oam add` will use it.

use std::collections::BTreeMap;

use oam_pkg::entry::{EntryFlags, EntryInput, entry};
use oam_pkg::json::Style;
use oam_pkg::lockdoc::LockDoc;
use oam_pkg::pick::EngineEnv;
use oam_pkg::registry::Registry;
use oam_pkg::resolve::{ManifestSource, ResolveError, RootManifest, resolve};
use oam_test_registry::{PackageVersion, Registry as FakeRegistry, Route, Universe};

/// A `ManifestSource` over the registry client: the production seam.
struct RegistrySource<'a> {
    registry: &'a Registry,
    rt: &'a tokio::runtime::Runtime,
    cache: BTreeMap<String, serde_json::Value>,
    fetches: usize,
}

impl RegistrySource<'_> {
    fn new<'a>(registry: &'a Registry, rt: &'a tokio::runtime::Runtime) -> RegistrySource<'a> {
        RegistrySource {
            registry,
            rt,
            cache: BTreeMap::new(),
            fetches: 0,
        }
    }
}

impl ManifestSource for RegistrySource<'_> {
    fn packument(&mut self, name: &str) -> Result<serde_json::Value, ResolveError> {
        // One fetch per package: a resolver asks for the same name more than
        // once (once per edge), and re-fetching would be a request per edge.
        if let Some(hit) = self.cache.get(name) {
            return Ok(hit.clone());
        }
        let packument =
            self.registry
                .packument(self.rt, name, 2)
                .map_err(|e| ResolveError::Source {
                    name: name.to_owned(),
                    reason: e.to_string(),
                })?;
        self.fetches += 1;
        self.cache.insert(name.to_owned(), packument.clone());
        Ok(packument)
    }
}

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

/// A universe with a shared transitive dependency: `@acme/cli` and
/// `@acme/other` both want `left-pad`, so a correct resolver hoists one copy.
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
                .file("index.js", "2"),
        )
        .unwrap()
        .publish(
            "@acme/cli",
            PackageVersion::new("2.0.0")
                .license("MIT")
                .bin("acme", "bin/acme.js")
                .dependency("left-pad", "^1.2.0"),
        )
        .unwrap()
        .publish(
            "@acme/other",
            PackageVersion::new("1.0.0")
                .license("MIT")
                .dependency("left-pad", "^1.2.0"),
        )
        .unwrap();
    universe
}

fn start() -> (FakeRegistry, Registry, tokio::runtime::Runtime) {
    let fake = FakeRegistry::start(universe()).expect("start the registry");
    let registry = Registry::new(Some(&fake.url()), client()).expect("a registry");
    (fake, registry, runtime())
}

/// A root that depends on two packages sharing a transitive dependency: the
/// resolved tree hoists one copy, and every key it produces is one `LockDoc`
/// accepts.
#[test]
fn the_read_path_produces_a_lockfile_that_round_trips() {
    let (fake, registry, rt) = start();
    let mut source = RegistrySource::new(&registry, &rt);

    let manifest = serde_json::json!({
        "name": "fixture-add",
        "version": "1.0.0",
        "dependencies": {
            "@acme/cli": "^2.0.0",
            "@acme/other": "^1.0.0"
        }
    });
    let root = RootManifest::from_manifest(&manifest).expect("a resolvable root");
    let tree = resolve(&root, &mut source, &EngineEnv::none(), &[], &[]).expect("resolve");

    // One shared left-pad at the top, not two nested copies.
    let keys = tree.keys();
    assert_eq!(
        keys.iter()
            .filter(|k| k.as_str() == "node_modules/left-pad")
            .count(),
        1,
        "one hoisted left-pad: {keys:?}"
    );
    assert!(
        keys.iter().any(|k| k == "node_modules/@acme/cli"),
        "the scoped package is placed: {keys:?}"
    );

    // Three distinct packages fetched, no matter how many edges asked for
    // them: the source caches, so a resolver that asks repeatedly costs no
    // extra requests.
    assert_eq!(
        source.fetches, 3,
        "one packument per package, not one per edge"
    );
    let requests = fake.requests_matching(&Route::Packuments);
    assert_eq!(requests.len(), 3, "three packument requests on the wire");

    // Every key the tree produces is one LockDoc accepts, and the entries
    // written from the tree round-trip through the lossless layer.
    let mut lock = LockDoc::new(Style::npm_default());
    let root_key = keys.iter().find(|k| k.is_empty()).expect("the root key");
    assert!(root_key.is_empty());

    // The root entry: the project's own manifest, with its dependencies.
    // (The root node's index is not needed -- the key `""` is what the entry
    // is written under; asserting it exists is what this line is for.)
    assert!(tree.at_key("").is_some(), "the tree has a root node");
    let root_entry = entry(&EntryInput {
        key: "",
        manifest: &manifest,
        name: manifest.get("name").and_then(serde_json::Value::as_str),
        integrity: None,
        resolved: None,
        in_bundle: false,
        is_top: true,
        flags: EntryFlags::default(),
    });
    lock.set_value("", &serde_json::Value::Object(root_entry))
        .expect("the root entry is writable");

    let mut placed = 0;
    for key in &keys {
        if key.is_empty() {
            continue;
        }
        let index = tree.at_key(key).expect("a live node for each key");
        let node = &tree.nodes[index];
        let flags = EntryFlags {
            dev: node.dev,
            optional: node.optional,
            dev_optional: node.dev && node.optional,
            peer: false,
            extraneous: false,
        };
        let written = entry(&EntryInput {
            key,
            manifest: &node.manifest,
            name: Some(&node.name),
            integrity: node.integrity.as_deref(),
            resolved: node.resolved.as_deref(),
            in_bundle: false,
            is_top: false,
            flags,
        });
        lock.set_value(key, &serde_json::Value::Object(written))
            .unwrap_or_else(|e| panic!("{key} is writable: {e}"));
        placed += 1;
    }
    assert!(placed >= 3, "the three packages are all recorded");

    // The written lockfile is valid JSON with the entries under their keys,
    // and reading it back gives the same bytes (the lossless guarantee).
    let bytes = lock.to_bytes();
    let text = String::from_utf8(bytes.clone()).expect("UTF-8");
    let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
    assert_eq!(parsed["lockfileVersion"], 3);
    let packages = parsed["packages"].as_object().expect("a packages map");
    assert!(packages.contains_key(""), "the root entry is written");
    assert!(
        packages.contains_key("node_modules/left-pad"),
        "the hoisted package is written"
    );
    let reparsed = LockDoc::parse(&bytes).expect("re-parse");
    assert_eq!(
        reparsed.to_bytes(),
        bytes,
        "read-then-write is byte-identical"
    );
}

/// A version pinned in the lockfile that still satisfies the range is reused,
/// so a second run does not churn the tree it already resolved.
#[test]
fn a_second_run_reuses_the_pinned_version() {
    let (_fake, registry, rt) = start();

    // First run: no pins, so the newest satisfying version wins.
    let mut source = RegistrySource::new(&registry, &rt);
    let root = RootManifest {
        name: Some("fixture-add".to_owned()),
        version: Some("1.0.0".to_owned()),
        dependencies: vec![("left-pad".to_owned(), "^1.2.0".to_owned())],
        ..Default::default()
    };
    let first = resolve(&root, &mut source, &EngineEnv::none(), &[], &[]).expect("first resolve");
    let index = first.at_key("node_modules/left-pad").expect("placed");
    assert_eq!(first.nodes[index].version.normalized(), "1.3.0");

    // Second run with that version pinned: it is reused even though the range
    // would still allow it (and 1.3.0 is already the newest, so pin 1.2.0 to
    // prove the pin is what decides).
    let mut source = RegistrySource::new(&registry, &rt);
    let second = resolve(
        &root,
        &mut source,
        &EngineEnv::none(),
        &[oam_pkg::resolve::Pin::new("left-pad", "1.2.0")],
        &[],
    )
    .expect("second resolve");
    let index = second.at_key("node_modules/left-pad").expect("placed");
    assert_eq!(
        second.nodes[index].version.normalized(),
        "1.2.0",
        "the pin decides, not the newest version"
    );
}

/// `oam update` end to end over the real registry client: an old pin that
/// still satisfies is dropped for the named package and kept for the others,
/// and the change report names what moved.
///
/// This is the integration proof for the whole update seam: `update::pins`
/// drops the pin, `resolve` re-picks the newest satisfying version through
/// `pick` and the HTTP client, and `update::changes` reports it by comparing
/// the lockfile it read against the tree it got. Each piece has its own
/// tests; only here do they run against one another.
#[test]
fn update_re_picks_only_the_named_package_and_reports_it() {
    let (_fake, registry, rt) = start();

    // A lockfile holding left-pad 1.2.0: it satisfies ^1.2.0 (so a plain
    // install would Keep it) but 1.3.0 is also published (so an update moves
    // it). `@acme/cli` is pinned the same way, to prove an update of
    // `left-pad` leaves it alone.
    let lock = LockDoc::parse(
        br#"{"lockfileVersion":3,"packages":{
            "":{"name":"fixture-add","version":"1.0.0",
                 "dependencies":{"left-pad":"^1.2.0","@acme/cli":"^2.0.0"}},
            "node_modules/left-pad":{"version":"1.2.0"},
            "node_modules/@acme/cli":{"version":"2.0.0"}}}"#,
    )
    .expect("a lockfile");

    let root = RootManifest {
        name: Some("fixture-add".to_owned()),
        version: Some("1.0.0".to_owned()),
        dependencies: vec![
            ("left-pad".to_owned(), "^1.2.0".to_owned()),
            ("@acme/cli".to_owned(), "^2.0.0".to_owned()),
        ],
        ..Default::default()
    };

    // Update only `left-pad`: its pin is dropped, `@acme/cli`'s survives.
    let named = vec!["left-pad".to_owned()];
    let pins = oam_pkg::update::pins(&lock, &named);
    assert!(
        pins.iter().all(|pin| pin.name != "left-pad"),
        "left-pad's pin is dropped: {pins:?}"
    );
    assert!(
        pins.iter()
            .any(|pin| pin.name == "@acme/cli" && pin.version == "2.0.0"),
        "@acme/cli's pin survives: {pins:?}"
    );

    let mut source = RegistrySource::new(&registry, &rt);
    let tree = resolve(&root, &mut source, &EngineEnv::none(), &pins, &[]).expect("update resolve");

    let index = tree
        .at_key("node_modules/left-pad")
        .expect("left-pad placed");
    assert_eq!(
        tree.nodes[index].version.normalized(),
        "1.3.0",
        "the newest version the ^1.2.0 range allows"
    );
    let index = tree
        .at_key("node_modules/@acme/cli")
        .expect("@acme/cli placed");
    assert_eq!(
        tree.nodes[index].version.normalized(),
        "2.0.0",
        "an un-named package keeps its pinned version"
    );

    // The report names exactly the move.
    let report = oam_pkg::update::changes(&lock, &tree);
    let left_pad: Vec<_> = report.iter().filter(|c| c.name == "left-pad").collect();
    assert_eq!(left_pad.len(), 1, "one change for left-pad: {report:?}");
    assert_eq!(left_pad[0].describe(), "left-pad 1.2.0 -> 1.3.0");
    assert!(
        report.iter().all(|c| c.name != "@acme/cli"),
        "@acme/cli did not move, so it is not reported: {report:?}"
    );
}

/// A dependency the registry does not have fails by name, through the real
/// client, rather than panicking or producing an empty tree.
#[test]
fn a_missing_package_fails_by_name_through_the_client() {
    let (_fake, registry, rt) = start();
    let mut source = RegistrySource::new(&registry, &rt);
    let root = RootManifest {
        name: Some("fixture-add".to_owned()),
        version: Some("1.0.0".to_owned()),
        dependencies: vec![("definitely-not-published".to_owned(), "^1.0.0".to_owned())],
        ..Default::default()
    };
    match resolve(&root, &mut source, &EngineEnv::none(), &[], &[]) {
        Err(ResolveError::Source { name, .. }) => {
            assert_eq!(name, "definitely-not-published");
        }
        other => panic!("expected a Source error, got {other:?}"),
    }
}

/// A range nothing on the registry satisfies fails as NoMatch, not as a
/// transport error: the packument was read fine, the range is the problem.
#[test]
fn an_unsatisfiable_range_is_reported_as_a_match_failure() {
    let (_fake, registry, rt) = start();
    let mut source = RegistrySource::new(&registry, &rt);
    let root = RootManifest {
        name: Some("fixture-add".to_owned()),
        version: Some("1.0.0".to_owned()),
        dependencies: vec![("left-pad".to_owned(), "^9.0.0".to_owned())],
        ..Default::default()
    };
    match resolve(&root, &mut source, &EngineEnv::none(), &[], &[]) {
        Err(ResolveError::NoMatch { name, spec }) => {
            assert_eq!(name, "left-pad");
            assert_eq!(spec, "^9.0.0");
        }
        other => panic!("expected NoMatch, got {other:?}"),
    }
}

/// A `file:` dependency in the root is refused before any request is made:
/// the refusal is about the shape of the project, not about the network.
/// `file:local` has no tarball extension, so npm-package-arg types it
/// `directory` (a `file:x.tgz` would be `file`), and the refusal names that.
#[test]
fn a_file_dependency_is_refused_without_fetching() {
    let fake = FakeRegistry::start(universe()).expect("start the registry");
    let registry = Registry::new(Some(&fake.url()), client()).expect("a registry");
    let rt = runtime();
    let mut source = RegistrySource::new(&registry, &rt);

    let root = RootManifest {
        name: Some("fixture-add".to_owned()),
        version: Some("1.0.0".to_owned()),
        dependencies: vec![("local".to_owned(), "file:local".to_owned())],
        ..Default::default()
    };
    match resolve(&root, &mut source, &EngineEnv::none(), &[], &[]) {
        Err(ResolveError::UnsupportedSpec { name, reason, .. }) => {
            assert_eq!(name, "local");
            assert!(reason.contains("directory"), "names the kind: {reason}");
        }
        other => panic!("expected an UnsupportedSpec refusal, got {other:?}"),
    }
    assert_eq!(
        fake.requests_matching(&Route::Packuments).len(),
        0,
        "a refused shape must not cost a request"
    );
}

/// An explicit request through the real client replaces a satisfying pin: the
/// `oam add foo@2` case, end to end.
#[test]
fn an_explicit_request_replaces_a_pin_through_the_client() {
    let (_fake, registry, rt) = start();
    let mut source = RegistrySource::new(&registry, &rt);

    let root = RootManifest {
        name: Some("fixture-add".to_owned()),
        version: Some("1.0.0".to_owned()),
        dependencies: vec![("left-pad".to_owned(), "^1.2.0".to_owned())],
        ..Default::default()
    };

    // Pinned at 1.2.0 and not explicit: the pin is kept.
    let kept = resolve(
        &root,
        &mut source,
        &EngineEnv::none(),
        &[oam_pkg::resolve::Pin::new("left-pad", "1.2.0")],
        &[],
    )
    .expect("resolve");
    let index = kept.at_key("node_modules/left-pad").expect("placed");
    assert_eq!(kept.nodes[index].version.normalized(), "1.2.0");

    // The same pin, but the user named the package: replaced by the pick.
    let mut source = RegistrySource::new(&registry, &rt);
    let replaced = resolve(
        &root,
        &mut source,
        &EngineEnv::none(),
        &[oam_pkg::resolve::Pin::new("left-pad", "1.2.0")],
        &["left-pad".to_owned()],
    )
    .expect("resolve");
    let index = replaced.at_key("node_modules/left-pad").expect("placed");
    assert_eq!(
        replaced.nodes[index].version.normalized(),
        "1.3.0",
        "an explicit request takes the newest satisfying version"
    );

    // And the replaced tree has no stale duplicate key.
    let keys = replaced.keys();
    let mut sorted = keys.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), keys.len(), "no duplicate keys: {keys:?}");
    assert_eq!(replaced.live().len(), keys.len());
}

/// A pin built from a lockfile entry (manifest included) reuses the pinned
/// version with ZERO packument requests on the wire: the source is never
/// called, so `fetches` stays 0 and the fake registry records none.
#[test]
fn a_manifest_pin_reuses_a_lockfile_version_with_no_packument_request() {
    let (fake, registry, rt) = start();

    let lock = LockDoc::parse(
        br#"{"lockfileVersion":3,"packages":{
            "":{"name":"fixture-add","version":"1.0.0",
                 "dependencies":{"left-pad":"^1.2.0"}},
            "node_modules/left-pad":{
                 "version":"1.2.0",
                 "resolved":"https://registry.example.invalid/left-pad/-/left-pad-1.2.0.tgz",
                 "integrity":"sha512-pinned-left-pad"}}}"#,
    )
    .expect("a lockfile");
    let pins = oam_pkg::plan::lockfile_pins(&lock);
    assert_eq!(pins.len(), 1);
    assert!(pins[0].manifest.is_some(), "the pin carries its manifest");

    let root = RootManifest {
        name: Some("fixture-add".to_owned()),
        version: Some("1.0.0".to_owned()),
        dependencies: vec![("left-pad".to_owned(), "^1.2.0".to_owned())],
        ..Default::default()
    };
    let mut source = RegistrySource::new(&registry, &rt);
    let tree = resolve(&root, &mut source, &EngineEnv::none(), &pins, &[])
        .expect("the pinned resolve succeeds");

    let index = tree
        .at_key("node_modules/left-pad")
        .expect("left-pad placed");
    assert_eq!(tree.nodes[index].version.normalized(), "1.2.0");
    assert_eq!(
        tree.nodes[index].resolved.as_deref(),
        Some("https://registry.example.invalid/left-pad/-/left-pad-1.2.0.tgz"),
        "the tarball URL comes from the lockfile entry"
    );
    assert_eq!(
        tree.nodes[index].integrity.as_deref(),
        Some("sha512-pinned-left-pad")
    );
    assert_eq!(source.fetches, 0, "the pinned package was never fetched");
    assert_eq!(
        fake.requests_matching(&Route::Packuments).len(),
        0,
        "zero packument requests on the wire"
    );
}

/// The same pin as a bare `name@version` (no manifest) still has to ask the
/// registry for the version's manifest: the fetch happens, the pin version is
/// still reused.
#[test]
fn a_bare_pin_still_fetches_the_packument_and_reuses_the_pin() {
    let (fake, registry, rt) = start();
    let root = RootManifest {
        name: Some("fixture-add".to_owned()),
        version: Some("1.0.0".to_owned()),
        dependencies: vec![("left-pad".to_owned(), "^1.2.0".to_owned())],
        ..Default::default()
    };
    let mut source = RegistrySource::new(&registry, &rt);
    let tree = resolve(
        &root,
        &mut source,
        &EngineEnv::none(),
        &[oam_pkg::resolve::Pin::new("left-pad", "1.2.0")],
        &[],
    )
    .expect("the bare-pin resolve succeeds");
    let index = tree
        .at_key("node_modules/left-pad")
        .expect("left-pad placed");
    assert_eq!(tree.nodes[index].version.normalized(), "1.2.0");
    assert_eq!(source.fetches, 1, "a bare pin asks the registry once");
    assert_eq!(fake.packument_fetches("left-pad"), 1);
}
