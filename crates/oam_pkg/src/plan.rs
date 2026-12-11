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

use crate::lockdoc::{LockDoc, ROOT_KEY};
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
    if !lock.contains(ROOT_KEY) {
        return Err(Stale::NoRootEntry);
    }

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

/// The `name@version` pins a lockfile holds, for reuse during resolution.
///
/// A pin is what keeps a non-frozen install from churning versions it did not
/// have to: the resolver reuses a pinned version that still satisfies its
/// range, and only re-picks when the range moved.
pub fn lockfile_pins(lock: &LockDoc) -> Vec<(String, String)> {
    let mut pins = Vec::new();
    for key in lock.keys() {
        let Some(entry) = lock.get(key) else { continue };
        let Some(name) = package_name_of_key(key) else {
            continue;
        };
        if let Some(version) = entry.version() {
            pins.push((name.to_owned(), version.to_owned()));
        }
    }
    pins.sort();
    pins.dedup();
    pins
}

/// The package name a `packages` key names: everything after the last
/// `node_modules/`, with a scope kept whole. `""` (the root) names nothing.
///
/// Mirrors `oam_loader::install`'s `lockfile_key_package`, but works on the
/// lossless document's keys rather than that crate's private reader.
pub fn package_name_of_key(key: &str) -> Option<&str> {
    if key.is_empty() {
        return None;
    }
    let at = key.rfind("node_modules/")?;
    let name = &key[at + "node_modules/".len()..];
    if name.is_empty() {
        return None;
    }
    Some(name)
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
                ("@scope/c".to_owned(), "3.0.0".to_owned()),
                ("b".to_owned(), "2.0.0".to_owned()),
                ("ms".to_owned(), "2.1.3".to_owned()),
            ],
            "a nested and a scoped key both name a package"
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
}
