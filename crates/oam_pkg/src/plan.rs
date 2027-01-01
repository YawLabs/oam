//! Deciding whether a lockfile still matches `package.json`.
//!
//! This is what non-frozen `oam install` needs, and it is the same check npm
//! makes before it reifies: if the lockfile already satisfies the manifest,
//! install from it; otherwise resolve, write, then install. Getting it wrong in
//! the *safe* direction costs a needless resolve; getting it wrong in the other
//! direction installs a tree the manifest does not describe, which is the
//! failure `--frozen-lockfile` exists to prevent in CI.
//!
//! # What npm compares
//!
//! npm's `isLockfileCurrent` (`@npmcli/arborist`'s `shrinkwrap.js`) does NOT
//! deep-compare the two files. It compares the four dependency maps of the root
//! entry against the manifest's, and asks whether the lockfile's *root* still
//! records what the project asks for:
//!
//! * every name in the manifest is present in the root entry, with the same
//!   specifier, for `dependencies`, `devDependencies`, `optionalDependencies`
//!   and `peerDependencies`; and
//! * the root entry records no dependency the manifest does not (a name
//!   removed from the manifest but left in the lockfile's root makes it stale).
//!
//! A dependency's own transitive graph is not compared: a specifier that still
//! matches can still resolve to a different version, and npm leaves that to the
//! resolver. That is why this check is cheap and why a lockfile that passes it
//! can still be rewritten by an install that resolves.
//!
//! # What is deliberately NOT checked
//!
//! `lockfileVersion`, `name`, `version`, and every field outside the four maps.
//! A lockfile from a future npm that still records the right root edges is
//! usable, and refusing it here would be stricter than npm for no gain -- the
//! reifier is what has to understand the entry shapes it reads.

use crate::lockdoc::LockDoc;
use crate::manifest::{DepKind, Manifest};

/// Why a lockfile is not current, in the terms npm reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stale {
    /// There is no lockfile at all.
    Missing,
    /// The lockfile has no root entry (`packages[""]`), so it records nothing
    /// about what the project asks for.
    NoRootEntry,
    /// The manifest asks for a dependency the lockfile's root does not record.
    NotInLockfile {
        /// Which dependency map.
        kind: DepKind,
        /// The dependency name.
        name: String,
    },
    /// The lockfile's root records a different specifier than the manifest.
    SpecDiffers {
        /// Which dependency map.
        kind: DepKind,
        /// The dependency name.
        name: String,
        /// The specifier `package.json` holds.
        manifest: String,
        /// The specifier the lockfile's root holds.
        lockfile: String,
    },
    /// The lockfile's root records a dependency the manifest no longer asks
    /// for.
    ExtraInLockfile {
        /// Which dependency map.
        kind: DepKind,
        /// The dependency name.
        name: String,
    },
    /// The lockfile's root and the manifest disagree on whether a peer is
    /// optional (`peerDependenciesMeta.<name>.optional`).
    ///
    /// The specifiers can match while this differs, and it is not cosmetic: a
    /// required peer is placed and fetched, an optional one is a constraint
    /// that is never fetched on its own. Keeping the old lockfile would install
    /// the wrong graph, so the lockfile is stale.
    PeerMetaDiffers {
        /// The peer name.
        name: String,
        /// `true` when the manifest marks the peer optional.
        manifest_optional: bool,
        /// `true` when the lockfile's root marks it optional.
        lockfile_optional: bool,
    },
}

impl Stale {
    /// A message naming what is out of date, for a diagnostic.
    pub fn message(&self) -> String {
        match self {
            Stale::Missing => "there is no package-lock.json".to_owned(),
            Stale::NoRootEntry => "package-lock.json has no root entry (packages[\"\"])".to_owned(),
            Stale::NotInLockfile { kind, name } => format!(
                "{name} is in package.json's {} but not in the lockfile's root",
                kind.key()
            ),
            Stale::SpecDiffers {
                kind,
                name,
                manifest,
                lockfile,
            } => format!(
                "{name} is {manifest} in package.json's {} but {lockfile} in the lockfile's root",
                kind.key()
            ),
            Stale::ExtraInLockfile { kind, name } => format!(
                "{name} is in the lockfile's root {} but no longer in package.json",
                kind.key()
            ),
            Stale::PeerMetaDiffers {
                name,
                manifest_optional,
                lockfile_optional,
            } => format!(
                "{name} is {} in package.json's peerDependencies but {} in the lockfile's root",
                if *manifest_optional {
                    "optional"
                } else {
                    "required"
                },
                if *lockfile_optional {
                    "optional"
                } else {
                    "required"
                },
            ),
        }
    }
}

/// Whether `lock` is current for `manifest`, npm's `isLockfileCurrent`.
///
/// `Ok(())` means the lockfile records exactly the root dependency request the
/// manifest makes, so it can be reified as-is. `Err(stale)` names the first
/// difference, in a fixed order so a caller's output is reproducible: first
/// every manifest dependency missing from or differing in the root (the four
/// maps in [`DepKind`] order, each name sorted), then every root dependency the
/// manifest no longer asks for (same order).
///
/// The comparison is on the specifier *text*: `^1.0.0` and `1.0.0` are
/// different requests and make the lockfile stale, which is npm's rule. A
/// caller that wants semantic equivalence would be guessing at the user's
/// intent -- `^1.0.0` and `~1.0.0` can both be satisfied by 1.0.5 today and
/// diverge tomorrow.
pub fn lockfile_is_current(manifest: &Manifest, lock: &LockDoc) -> Result<(), Stale> {
    let Some(root) = lock.root() else {
        return Err(Stale::NoRootEntry);
    };

    for kind in DepKind::ALL {
        // Every manifest dependency must be in the root entry with the same
        // specifier. Sorted, so the reported difference is deterministic.
        let mut wanted: Vec<(String, String)> = manifest
            .deps(kind)
            .map(|(name, spec)| {
                (
                    name.to_owned(),
                    spec.as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        wanted.sort();
        for (name, spec) in wanted {
            match root.dep(kind, &name) {
                Some(recorded) => {
                    // `EntryRef::dep` already hands back a `&str` (the manifest
                    // side above reads a whole `Node`, which is why that arm
                    // needs `as_str`); a value that is not a string at all
                    // reads as `None` there and lands in the `None` arm.
                    if recorded != spec {
                        return Err(Stale::SpecDiffers {
                            kind,
                            name,
                            manifest: spec,
                            lockfile: recorded.to_owned(),
                        });
                    }
                }
                None => {
                    return Err(Stale::NotInLockfile { kind, name });
                }
            }
        }
    }

    // And the root entry must not record a name the manifest dropped. This is
    // a second pass, after every map's manifest side, so a dependency that
    // moved maps (`dependencies` -> `devDependencies`) reports as missing from
    // the map it moved to -- true and actionable -- rather than as "no longer
    // in package.json", which would be false: it still is, just elsewhere.
    for kind in DepKind::ALL {
        let mut recorded: Vec<String> = root.deps(kind).map(|(name, _)| name.to_owned()).collect();
        recorded.sort();
        for name in recorded {
            if manifest.dep(kind, &name).is_none() {
                return Err(Stale::ExtraInLockfile { kind, name });
            }
        }
    }

    // And the two roots must agree on which peers are optional. The same rule
    // as for the specifiers above: the map is compared by meaning, not text
    // (`{"optional": false}` and no entry are both "required"), and only for
    // names the peer map actually lists -- a `peerDependenciesMeta` entry for a
    // name that is not a peer has no edge to soften.
    let manifest_meta = manifest
        .field("peerDependenciesMeta")
        .map(crate::json::Node::to_value);
    let lock_meta = root
        .field("peerDependenciesMeta")
        .map(crate::json::Node::to_value);
    let manifest_peers: std::collections::BTreeSet<String> = manifest
        .deps(DepKind::Peer)
        .map(|(name, _)| name.to_owned())
        .collect();
    let lock_peers: std::collections::BTreeSet<String> = root
        .deps(DepKind::Peer)
        .map(|(name, _)| name.to_owned())
        .collect();
    for name in manifest_peers.union(&lock_peers) {
        let manifest_optional = manifest_peers.contains(name)
            && crate::entry::optional_peer(manifest_meta.as_ref(), name);
        let lockfile_optional =
            lock_peers.contains(name) && crate::entry::optional_peer(lock_meta.as_ref(), name);
        if manifest_optional != lockfile_optional {
            return Err(Stale::PeerMetaDiffers {
                name: name.clone(),
                manifest_optional,
                lockfile_optional,
            });
        }
    }
    Ok(())
}

/// The root dependency request a resolver needs, read from a manifest.
///
/// Shared by `oam add` and non-frozen `oam install` so both resolve from the
/// same view of the project -- a divergence here would mean the two commands
/// could disagree about what the project asks for.
///
/// # Errors
///
/// [`crate::resolve::ResolveError::Unsupported`] for a shape the resolver does
/// not model (workspaces), refused here rather than at placement time so a
/// caller can report it before doing anything.
pub fn root_request(
    manifest: &Manifest,
) -> Result<crate::resolve::RootManifest, crate::resolve::ResolveError> {
    let mut value = serde_json::Map::new();
    if let Some(name) = manifest.name() {
        value.insert(
            "name".to_owned(),
            serde_json::Value::String(name.to_owned()),
        );
    }
    if let Some(version) = manifest.version() {
        value.insert(
            "version".to_owned(),
            serde_json::Value::String(version.to_owned()),
        );
    }
    for (kind, key) in [
        (DepKind::Prod, "dependencies"),
        (DepKind::Dev, "devDependencies"),
        (DepKind::Optional, "optionalDependencies"),
        (DepKind::Peer, "peerDependencies"),
    ] {
        let mut map = serde_json::Map::new();
        for (name, spec) in manifest.deps(kind) {
            map.insert(
                name.to_owned(),
                serde_json::Value::String(spec.as_str().unwrap_or_default().to_owned()),
            );
        }
        if !map.is_empty() {
            value.insert(key.to_owned(), serde_json::Value::Object(map));
        }
    }
    // `peerDependenciesMeta` decides which of the root's peer edges are
    // optional, so it has to travel with the peer map into `from_manifest`;
    // without it a root optional peer would resolve as a required one.
    if let Some(meta) = manifest.field("peerDependenciesMeta") {
        value.insert("peerDependenciesMeta".to_owned(), meta.to_value());
    }
    // A `workspaces` field is what `from_manifest` refuses. Carry its presence
    // through so the refusal happens there rather than being silently lost.
    if manifest.field("workspaces").is_some() {
        value.insert(
            "workspaces".to_owned(),
            serde_json::Value::Array(Vec::new()),
        );
    }
    crate::resolve::RootManifest::from_manifest(&serde_json::Value::Object(value))
}

/// The lockfile pins, for reuse during resolution.
///
/// A pin is what keeps a non-frozen install from churning versions it did not
/// have to: the resolver reuses a pinned version that still satisfies its
/// range, and only re-picks when the range moved.
///
/// Every pin also carries the manifest rebuilt from its lockfile entry when
/// the entry is a complete registry entry (`resolved` and `integrity`
/// present): its `dist` (tarball + integrity plus the entry's `version`) and
/// the manifest fields npm copies into an entry (`dependencies`, `bin`,
/// `engines`, ...). That is everything the resolver reads off a reused pin,
/// so a package the lockfile already pins costs no packument request. A bare
/// entry (no `resolved`, no `integrity` -- a link or a bundled copy) stays a
/// `name@version`-only pin and still asks the registry.
pub fn lockfile_pins(lock: &LockDoc) -> Vec<crate::resolve::Pin> {
    let mut pins: Vec<crate::resolve::Pin> = Vec::new();
    for key in lock.keys() {
        let Some(entry) = lock.get(key) else { continue };
        let Some(name) = package_name_of_key(key) else {
            continue;
        };
        if let Some(version) = entry.version() {
            let pin = match pinned_manifest(entry, name, version) {
                Some(manifest) => crate::resolve::Pin::with_manifest(name, version, manifest),
                None => crate::resolve::Pin::new(name, version),
            };
            pins.push(pin);
        }
    }
    pins.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.version.cmp(&b.version)));
    pins.dedup_by(|a, b| a.name == b.name && a.version == b.version);
    pins
}

/// The manifest a lockfile entry records for its package, rebuilt from the
/// fields npm copied into it, or `None` when the entry is not a complete
/// registry entry.
///
/// The `dist` object is synthesized from the entry's own `resolved` and
/// `integrity` (what `node_from_manifest` reads), and every manifest field
/// npm stores on the entry comes back under its manifest name. `version` is
/// the entry's version and `name` the entry's `name` (an alias) or the name
/// the key names.
fn pinned_manifest(
    entry: crate::lockdoc::EntryRef<'_>,
    name: &str,
    version: &str,
) -> Option<serde_json::Value> {
    // A link's `resolved` is a directory path, not a tarball URL, and it has
    // no integrity: it is never a registry manifest.
    if entry.flag(crate::lockdoc::Flag::Link) {
        return None;
    }
    let resolved = entry.resolved()?;
    let integrity = entry.integrity()?;
    let mut manifest = serde_json::Map::new();
    manifest.insert(
        "name".to_owned(),
        serde_json::Value::String(entry.name().unwrap_or(name).to_owned()),
    );
    manifest.insert(
        "version".to_owned(),
        serde_json::Value::String(version.to_owned()),
    );
    for key in crate::entry::PKG_META_KEYS {
        // `version` is set above; `_integrity` is npm's manifest spelling of
        // the entry's `integrity`, which lives in `dist.integrity` here.
        if key == "version" || key == "_integrity" {
            continue;
        }
        if let Some(value) = entry.field(key) {
            manifest.insert(key.to_owned(), value.to_value());
        }
    }
    manifest.insert(
        "dist".to_owned(),
        serde_json::json!({ "tarball": resolved, "integrity": integrity }),
    );
    Some(serde_json::Value::Object(manifest))
}

/// The package name a `packages` key names, delegating to
/// [`crate::lockdoc::package_name_of_key`], the strict canonical key
/// validator. `""` (the root) and a workspace directory name nothing.
pub fn package_name_of_key(key: &str) -> Option<&str> {
    crate::lockdoc::package_name_of_key(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::Style;

    fn manifest(text: &str) -> Manifest {
        Manifest::parse(text.as_bytes()).expect("a manifest")
    }

    fn lock(text: &str) -> LockDoc {
        LockDoc::parse(text.as_bytes()).expect("a lockfile")
    }

    /// A lockfile whose root records exactly what the manifest asks for is
    /// current.
    #[test]
    fn a_matching_lockfile_is_current() {
        let manifest = manifest(
            r#"{"name":"x","version":"1.0.0","dependencies":{"ms":"^2.1.3"},
                "devDependencies":{"semver":"^7.5.0"}}"#,
        );
        let lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x","version":"1.0.0",
                     "dependencies":{"ms":"^2.1.3"},
                     "devDependencies":{"semver":"^7.5.0"}},
                "node_modules/ms":{"version":"2.1.3"},
                "node_modules/semver":{"version":"7.5.0","dev":true}}}"#,
        );
        assert_eq!(lockfile_is_current(&manifest, &lock), Ok(()));
    }

    /// A specifier that changed makes it stale, and the message names both.
    #[test]
    fn a_changed_specifier_is_stale() {
        let manifest = manifest(r#"{"name":"x","dependencies":{"ms":"^2.2.0"}}"#);
        let lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x","dependencies":{"ms":"^2.1.3"}},
                "node_modules/ms":{"version":"2.1.3"}}}"#,
        );
        match lockfile_is_current(&manifest, &lock) {
            Err(Stale::SpecDiffers {
                name,
                manifest,
                lockfile,
                ..
            }) => {
                assert_eq!(name, "ms");
                assert_eq!(manifest, "^2.2.0");
                assert_eq!(lockfile, "^2.1.3");
            }
            other => panic!("expected SpecDiffers, got {other:?}"),
        }
    }

    /// A dependency added to the manifest is stale.
    #[test]
    fn a_new_manifest_dependency_is_stale() {
        let manifest =
            manifest(r#"{"name":"x","dependencies":{"ms":"^2.1.3","left-pad":"^1.3.0"}}"#);
        let lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x","dependencies":{"ms":"^2.1.3"}},
                "node_modules/ms":{"version":"2.1.3"}}}"#,
        );
        match lockfile_is_current(&manifest, &lock) {
            Err(Stale::NotInLockfile { kind, name }) => {
                assert_eq!(kind, DepKind::Prod);
                assert_eq!(name, "left-pad");
            }
            other => panic!("expected NotInLockfile, got {other:?}"),
        }
    }

    /// A dependency removed from the manifest but left in the lockfile's root
    /// is stale too -- npm rewrites the root, so leaving it would install a
    /// package the project no longer asks for.
    #[test]
    fn a_dropped_manifest_dependency_is_stale() {
        let manifest = manifest(r#"{"name":"x","dependencies":{"ms":"^2.1.3"}}"#);
        let lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x","dependencies":{"ms":"^2.1.3","left-pad":"^1.3.0"}},
                "node_modules/ms":{"version":"2.1.3"},
                "node_modules/left-pad":{"version":"1.3.0"}}}"#,
        );
        match lockfile_is_current(&manifest, &lock) {
            Err(Stale::ExtraInLockfile { kind, name }) => {
                assert_eq!(kind, DepKind::Prod);
                assert_eq!(name, "left-pad");
            }
            other => panic!("expected ExtraInLockfile, got {other:?}"),
        }
    }

    /// A lockfile with no root entry records nothing about the request, so it
    /// is stale rather than "vacuously current".
    #[test]
    fn a_lockfile_without_a_root_entry_is_stale() {
        let manifest = manifest(r#"{"name":"x","dependencies":{"ms":"^2.1.3"}}"#);
        let lock =
            lock(r#"{"lockfileVersion":3,"packages":{"node_modules/ms":{"version":"2.1.3"}}}"#);
        assert_eq!(
            lockfile_is_current(&manifest, &lock),
            Err(Stale::NoRootEntry)
        );
    }

    /// An empty manifest with an empty root is current: there is nothing to
    /// disagree about, and npm installs an empty tree.
    #[test]
    fn an_empty_project_is_current() {
        let manifest = manifest(r#"{"name":"x","version":"1.0.0"}"#);
        let lock = lock(r#"{"lockfileVersion":3,"packages":{"":{"name":"x","version":"1.0.0"}}}"#);
        assert_eq!(lockfile_is_current(&manifest, &lock), Ok(()));
    }

    /// A dev dependency is compared in its own map: the same name in
    /// `dependencies` on one side and `devDependencies` on the other is a
    /// difference, not a match.
    #[test]
    fn a_dependency_moving_between_maps_is_stale() {
        let manifest = manifest(r#"{"name":"x","devDependencies":{"ms":"^2.1.3"}}"#);
        let lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x","dependencies":{"ms":"^2.1.3"}},
                "node_modules/ms":{"version":"2.1.3"}}}"#,
        );
        // The manifest's dev entry is not in the root's devDependencies.
        match lockfile_is_current(&manifest, &lock) {
            Err(Stale::NotInLockfile { kind, name }) => {
                assert_eq!(kind, DepKind::Dev);
                assert_eq!(name, "ms");
            }
            other => panic!("expected NotInLockfile for dev, got {other:?}"),
        }
    }

    /// A transitive-only difference is NOT stale: the check is about the root
    /// request, and a version that still satisfies its range may legitimately
    /// differ from what the resolver would pick today.
    #[test]
    fn a_transitive_difference_is_not_stale() {
        let manifest = manifest(r#"{"name":"x","dependencies":{"a":"^1.0.0"}}"#);
        // The lockfile records a different transitive version of `b` than a
        // fresh resolve would pick; the root request still matches.
        let lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x","dependencies":{"a":"^1.0.0"}},
                "node_modules/a":{"version":"1.0.0","dependencies":{"b":"^1.0.0"}},
                "node_modules/b":{"version":"1.0.1"}}}"#,
        );
        assert_eq!(lockfile_is_current(&manifest, &lock), Ok(()));
    }

    /// The pins a lockfile holds, for reuse.
    #[test]
    fn pins_are_read_from_the_lockfile() {
        let lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x","dependencies":{"ms":"^2.1.3"}},
                "node_modules/ms":{"version":"2.1.3"},
                "node_modules/a/node_modules/b":{"version":"2.0.0"},
                "node_modules/@scope/c":{"version":"3.0.0"}}}"#,
        );
        let pins = lockfile_pins(&lock);
        assert_eq!(
            pins,
            vec![
                crate::resolve::Pin::new("@scope/c", "3.0.0"),
                crate::resolve::Pin::new("b", "2.0.0"),
                crate::resolve::Pin::new("ms", "2.1.3"),
            ],
            "a nested and a scoped key both name a package; an entry with no \
             resolved/integrity stays a bare pin"
        );
    }

    /// A complete registry entry's pin carries the manifest rebuilt from the
    /// entry: `dist` from `resolved`/`integrity`, and the manifest fields npm
    /// copies (dependencies, bin, engines, os/cpu/libc, license, ...), so the
    /// resolver can reuse it without a packument fetch.
    #[test]
    fn a_complete_entry_pin_carries_its_rebuilt_manifest() {
        let lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x","dependencies":{"a":"^1.0.0"}},
                "node_modules/a":{
                    "version":"1.2.3",
                    "resolved":"https://registry.example.test/a/-/a-1.2.3.tgz",
                    "integrity":"sha512-AAAA",
                    "license":"MIT",
                    "bin":{"a":"bin/a.js"},
                    "engines":{"node":">=18"},
                    "dependencies":{"b":"^2.0.0"},
                    "optionalDependencies":{"c":"^3.0.0"},
                    "peerDependencies":{"p":"^4.0.0"},
                    "peerDependenciesMeta":{"p":{"optional":true}},
                    "os":["linux"],
                    "hasInstallScript":true}}}"#,
        );
        let pins = lockfile_pins(&lock);
        assert_eq!(pins.len(), 1);
        let pin = &pins[0];
        assert_eq!(pin.name, "a");
        assert_eq!(pin.version, "1.2.3");
        let manifest = pin.manifest.as_ref().expect("a rebuilt manifest");
        assert_eq!(manifest["name"], "a");
        assert_eq!(manifest["version"], "1.2.3");
        assert_eq!(
            manifest["dist"]["tarball"],
            "https://registry.example.test/a/-/a-1.2.3.tgz"
        );
        assert_eq!(manifest["dist"]["integrity"], "sha512-AAAA");
        assert_eq!(manifest["license"], "MIT");
        assert_eq!(manifest["bin"]["a"], "bin/a.js");
        assert_eq!(manifest["engines"]["node"], ">=18");
        assert_eq!(manifest["dependencies"]["b"], "^2.0.0");
        assert_eq!(manifest["optionalDependencies"]["c"], "^3.0.0");
        assert_eq!(manifest["peerDependencies"]["p"], "^4.0.0");
        assert_eq!(manifest["peerDependenciesMeta"]["p"]["optional"], true);
        assert_eq!(manifest["os"][0], "linux");
        assert_eq!(manifest["hasInstallScript"], true);
        assert!(
            manifest.get("resolved").is_none() && manifest.get("integrity").is_none(),
            "the entry's own resolved/integrity live under dist: {manifest}"
        );
    }

    /// An entry missing either `resolved` or `integrity` is not complete enough
    /// to synthesize a manifest from: it stays a bare pin (the resolver then
    /// consults the registry, as it always did).
    #[test]
    fn an_incomplete_entry_stays_a_bare_pin() {
        let lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x"},
                "node_modules/a":{"version":"1.0.0",
                    "resolved":"https://registry.example.test/a/-/a-1.0.0.tgz"},
                "node_modules/b":{"version":"1.0.0","integrity":"sha512-BBBB"},
                "node_modules/c":{"version":"1.0.0","link":true,
                    "resolved":"packages/c"}}}"#,
        );
        let pins = lockfile_pins(&lock);
        assert_eq!(
            pins,
            vec![
                crate::resolve::Pin::new("a", "1.0.0"),
                crate::resolve::Pin::new("b", "1.0.0"),
                crate::resolve::Pin::new("c", "1.0.0"),
            ]
        );
    }

    /// The key parser: the root names nothing, a node_modules path names its
    /// package, and a scoped name is kept whole.
    #[test]
    fn package_names_come_from_keys() {
        assert_eq!(package_name_of_key(""), None);
        assert_eq!(package_name_of_key("node_modules/ms"), Some("ms"));
        assert_eq!(
            package_name_of_key("node_modules/@scope/c"),
            Some("@scope/c")
        );
        assert_eq!(
            package_name_of_key("node_modules/a/node_modules/b"),
            Some("b")
        );
        // A workspace member's key is its directory, not a node_modules path.
        assert_eq!(package_name_of_key("packages/a"), None);
    }

    /// The root request carries all four maps, and a workspace is refused.
    #[test]
    fn the_root_request_carries_the_four_maps() {
        let parsed = manifest(
            r#"{"name":"x","version":"1.0.0",
                "dependencies":{"a":"^1.0.0"},
                "devDependencies":{"b":"^2.0.0"},
                "optionalDependencies":{"c":"^3.0.0"},
                "peerDependencies":{"d":"^4.0.0"}}"#,
        );
        let root = root_request(&parsed).expect("a resolvable root");
        assert_eq!(root.name.as_deref(), Some("x"));
        assert_eq!(root.version.as_deref(), Some("1.0.0"));
        assert_eq!(
            root.dependencies,
            vec![("a".to_owned(), "^1.0.0".to_owned())]
        );
        assert_eq!(
            root.dev_dependencies,
            vec![("b".to_owned(), "^2.0.0".to_owned())]
        );
        assert_eq!(
            root.optional_dependencies,
            vec![("c".to_owned(), "^3.0.0".to_owned())]
        );
        assert_eq!(
            root.peer_dependencies,
            vec![("d".to_owned(), "^4.0.0".to_owned())]
        );

        // A workspace is refused, before anything is resolved.
        let ws = manifest(r#"{"name":"x","workspaces":["packages/*"]}"#);
        match root_request(&ws) {
            Err(crate::resolve::ResolveError::Unsupported { what }) => {
                assert!(what.contains("workspace"), "{what}");
            }
            other => panic!("expected a workspace refusal, got {other:?}"),
        }
    }

    /// A lockfile built fresh (no root entry) is stale, which is what makes
    /// `oam install` resolve on a first run rather than failing.
    #[test]
    fn a_fresh_lockfile_is_stale() {
        let manifest = manifest(r#"{"name":"x","dependencies":{"ms":"^2.1.3"}}"#);
        let lock = LockDoc::new(Style::npm_default());
        assert_eq!(
            lockfile_is_current(&manifest, &lock),
            Err(Stale::NoRootEntry)
        );
    }

    /// The root request carries `peerDependenciesMeta` through to the resolver,
    /// so a root optional peer resolves as optional (never fetched) and a root
    /// required peer stays required.
    #[test]
    fn the_root_request_carries_optional_peers() {
        let parsed = manifest(
            r#"{"name":"x","version":"1.0.0",
                "peerDependencies":{"opt":"^1.0.0","req":"^2.0.0"},
                "peerDependenciesMeta":{"opt":{"optional":true}}}"#,
        );
        let root = root_request(&parsed).expect("a resolvable root");
        assert_eq!(
            root.optional_peers.iter().cloned().collect::<Vec<_>>(),
            vec!["opt".to_owned()],
            "the optional peer travels with the request"
        );
        // The map itself is not a dependency: it only marks which peer is
        // optional.
        assert_eq!(
            root.peer_dependencies
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>(),
            vec!["opt", "req"]
        );
    }

    /// An optional peer whose provider the project depends on is current: the
    /// lockfile records the same peer map and the same `peerDependenciesMeta`.
    #[test]
    fn a_matching_optional_peer_is_current() {
        let manifest = manifest(
            r#"{"name":"x","version":"1.0.0",
                "dependencies":{"ms":"^2.0.0"},
                "peerDependencies":{"ms":"^2.0.0"},
                "peerDependenciesMeta":{"ms":{"optional":true}}}"#,
        );
        let lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x","version":"1.0.0",
                     "dependencies":{"ms":"^2.0.0"},
                     "peerDependencies":{"ms":"^2.0.0"},
                     "peerDependenciesMeta":{"ms":{"optional":true}}},
                "node_modules/ms":{"version":"2.0.0"}}}"#,
        );
        assert_eq!(lockfile_is_current(&manifest, &lock), Ok(()));
    }

    /// Flipping a peer between optional and required is stale even though the
    /// specifier text did not move: a required peer is fetched and placed, an
    /// optional one is not, so the lockfile describes a different graph.
    #[test]
    fn a_peer_that_became_required_is_stale() {
        let manifest = manifest(r#"{"name":"x","peerDependencies":{"ms":"^2.0.0"}}"#);
        let lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x",
                     "peerDependencies":{"ms":"^2.0.0"},
                     "peerDependenciesMeta":{"ms":{"optional":true}}}}}"#,
        );
        match lockfile_is_current(&manifest, &lock) {
            Err(Stale::PeerMetaDiffers {
                name,
                manifest_optional,
                lockfile_optional,
            }) => {
                assert_eq!(name, "ms");
                assert!(!manifest_optional, "required in the manifest");
                assert!(lockfile_optional, "optional in the lockfile root");
            }
            other => panic!("expected PeerMetaDiffers, got {other:?}"),
        }
    }

    /// The other direction is stale too: a peer that became optional.
    #[test]
    fn a_peer_that_became_optional_is_stale() {
        let manifest = manifest(
            r#"{"name":"x","peerDependencies":{"ms":"^2.0.0"},
                "peerDependenciesMeta":{"ms":{"optional":true}}}"#,
        );
        let lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x","peerDependencies":{"ms":"^2.0.0"}}}}"#,
        );
        match lockfile_is_current(&manifest, &lock) {
            Err(Stale::PeerMetaDiffers {
                name,
                manifest_optional,
                lockfile_optional,
            }) => {
                assert_eq!(name, "ms");
                assert!(manifest_optional);
                assert!(!lockfile_optional);
            }
            other => panic!("expected PeerMetaDiffers, got {other:?}"),
        }
    }

    /// `{"optional": false}` and an absent entry mean the same thing, and a
    /// meta entry for a name the peer map does not list has no edge to soften:
    /// neither makes the lockfile stale. A lockfile that carries extra meta
    /// for a non-peer is left alone rather than reported as a difference.
    #[test]
    fn equivalent_peer_meta_is_not_stale() {
        let explicit_false = manifest(
            r#"{"name":"x","peerDependencies":{"ms":"^2.0.0"},
                "peerDependenciesMeta":{"ms":{"optional":false}}}"#,
        );
        let plain_lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x","peerDependencies":{"ms":"^2.0.0"}}}}"#,
        );
        assert_eq!(lockfile_is_current(&explicit_false, &plain_lock), Ok(()));

        let non_peer_meta = manifest(
            r#"{"name":"x","peerDependencies":{"ms":"^2.0.0"},
                "peerDependenciesMeta":{"other":{"optional":true}}}"#,
        );
        assert_eq!(
            lockfile_is_current(&non_peer_meta, &plain_lock),
            Ok(()),
            "a meta entry for a name that is not a peer is not a peer difference"
        );
    }
}
