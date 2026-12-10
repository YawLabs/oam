//! `oam update`: re-resolving the lockfile to the best version inside the
//! ranges `package.json` already declares.
//!
//! There is no separate algorithm here, and that is the point. The resolver
//! ([`crate::resolve`]) already reuses a version the caller pinned when that
//! version still satisfies its range; an update is exactly the same resolve
//! with the pins for the packages being updated *dropped*. A dropped pin
//! means the edge falls through to `npm-pick-manifest`'s choice, which is the
//! newest version satisfying the range -- so:
//!
//! * `oam update ms` re-picks `ms` and nothing else: every other package keeps
//!   the version its pin holds.
//! * `oam update` (no names) drops every pin, so the whole tree re-picks.
//!
//! Because the ranges come from [`crate::plan::root_request`], which reads
//! `package.json`, an update can never cross a declared range; it can only
//! move a package up to the newest version that range already allows. That is
//! what makes `oam update` and `oam install` differ: install resolves the
//! *minimal* change to make the lockfile describe the manifest (pins kept),
//! while update resolves the *maximal* version the manifest permits (pins
//! dropped). Neither ever rewrites `package.json`.
//!
//! # What this module owns
//!
//! The two decisions the CLI should not be making on its own:
//!
//! * [`pins`] -- which lockfile pins survive an update of `names`.
//! * [`changes`] -- what moved, as a report, computed by comparing the
//!   lockfile as it was against the tree as it now is. This is what a caller
//!   prints, and it is also what the trust check reads (a trusted package
//!   whose version moved is about to run new install scripts).
//!
//! It does no I/O: like `remove`, the caller reads the documents, calls this,
//! and writes.

use crate::lockdoc::LockDoc;
use crate::plan::{lockfile_pins, package_name_of_key};
use crate::resolve::Tree;

// ── The change report ───────────────────────────────────────────────────

/// One package whose version moved.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Changed {
    /// The package name.
    pub name: String,
    /// The version the lockfile held, `None` when the package is new to the
    /// tree (a dependency added to `package.json` since the last resolve).
    pub from: Option<String>,
    /// The version the tree now holds.
    pub to: String,
}

impl Changed {
    /// `name 1.2.3 -> 1.4.0`, or `name (new) -> 1.4.0` for a package with no
    /// previous version. A `from` equal to `to` never reaches here: a change
    /// record is only built for a real move.
    pub fn describe(&self) -> String {
        match &self.from {
            Some(from) => format!("{} {} -> {}", self.name, from, self.to),
            None => format!("{} (new) -> {}", self.name, self.to),
        }
    }
}

/// What one update did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Update {
    /// The packages whose version moved, sorted by name.
    pub changes: Vec<Changed>,
    /// The names the user asked for that no dependency map of `package.json`
    /// listed. npm reports these and carries on, so this is not an error --
    /// but note that `oam update` cannot move a transitive-only dependency by
    /// name yet, so a name that is only transitive lands here and its version
    /// is left as the pin holds it.
    pub absent: Vec<String>,
}

impl Update {
    /// Whether anything changed. A no-op update leaves the lockfile's bytes
    /// alone, which is what keeps `oam update` from churning a file it did
    /// not have to.
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

// ── The pins ────────────────────────────────────────────────────────────

/// The lockfile pins that survive an update of `names`.
///
/// With no names, every pin is dropped and the whole tree re-picks. With
/// names, only those names' pins are dropped -- the resolver then re-picks
/// just them, and every other package keeps the version it had. A name that
/// appears in no pin (new to the manifest, or transitive-only) simply has
/// nothing to drop.
///
/// This is the one place the update/install distinction lives, so it is worth
/// being explicit about why it is a *drop* rather than a "force upgrade" flag
/// threaded through the resolver: the resolver's existing rule is "reuse a
/// pin that still satisfies, else pick", which is precisely npm's
/// `npm-pick-manifest` behaviour, and re-expressing an update as a pin set
/// keeps the two paths from drifting.
pub fn pins(lock: &LockDoc, names: &[String]) -> Vec<(String, String)> {
    let all = lockfile_pins(lock);
    if names.is_empty() {
        return Vec::new();
    }
    all.into_iter()
        .filter(|(name, _)| !names.iter().any(|wanted| wanted == name))
        .collect()
}

/// The names a user asked to update that are not direct dependencies.
///
/// Checked against the manifest's four maps, so `oam update foo` where `foo`
/// is only a transitive dependency reports `foo` here instead of pretending
/// to have done something. Sorted and de-duplicated so the report is stable.
pub fn absent(manifest: &crate::manifest::Manifest, names: &[String]) -> Vec<String> {
    let mut absent: Vec<String> = names
        .iter()
        .filter(|name| manifest.kinds_of(name).is_empty())
        .cloned()
        .collect();
    absent.sort();
    absent.dedup();
    absent
}

// ── The report ──────────────────────────────────────────────────────────

/// The version `lock` holds for each package name, for the change report.
///
/// A lockfile can hold two entries for one name at different depths (a nested
/// duplicate), so the collision has to be resolved rather than reported: the
/// FIRST key in file order wins, and npm writes a hoisted copy before a nested
/// one. Comparing every entry would read a duplicate appearing as a change,
/// which it is not -- and the update that produced it did not move anything.
fn versions_by_name(lock: &LockDoc) -> std::collections::BTreeMap<String, String> {
    let mut versions: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    for key in lock.keys() {
        let Some(entry) = lock.get(key) else { continue };
        let Some(name) = package_name_of_key(key) else {
            continue;
        };
        if let Some(version) = entry.version() {
            // The first key wins: `keys()` is in file order, and npm writes
            // the hoisted copy before a nested one.
            versions
                .entry(name.to_owned())
                .or_insert_with(|| version.to_owned());
        }
    }
    versions
}

/// Compares the lockfile as it was against the tree as it now is, and reports
/// every package whose version moved.
///
/// `before` is the lockfile read from disk before the resolve; `tree` is what
/// the resolver produced. Both are read-only here, so a caller can build the
/// report before deciding whether to write.
pub fn changes(before: &LockDoc, tree: &Tree) -> Vec<Changed> {
    let old = versions_by_name(before);
    let mut changes: Vec<Changed> = Vec::new();
    for index in tree.live() {
        let node = &tree.nodes[index];
        if node.is_root {
            continue;
        }
        let now = node.version.to_string();
        match old.get(&node.name) {
            Some(before) if *before == now => {}
            Some(before) => changes.push(Changed {
                name: node.name.clone(),
                from: Some(before.clone()),
                to: now,
            }),
            None => changes.push(Changed {
                name: node.name.clone(),
                from: None,
                to: now,
            }),
        }
    }
    changes.sort();
    changes.dedup();
    changes
}

/// The full report for an update: what moved, and which requested names were
/// not dependencies.
pub fn report(
    before: &LockDoc,
    tree: &Tree,
    manifest: &crate::manifest::Manifest,
    names: &[String],
) -> Update {
    Update {
        changes: changes(before, tree),
        absent: absent(manifest, names),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock(text: &str) -> LockDoc {
        LockDoc::parse(text.as_bytes()).expect("a lockfile")
    }

    fn tree_of(nodes: &[(&str, &str)]) -> Tree {
        use crate::resolve::Node;
        use crate::semver::Version;
        use std::collections::BTreeMap;
        let mut tree = Tree {
            nodes: vec![Node {
                name: "root".to_owned(),
                version: Version::parse("1.0.0").unwrap(),
                manifest: serde_json::Value::Object(serde_json::Map::new()),
                resolved: None,
                integrity: None,
                parent: None,
                children: BTreeMap::new(),
                edges_out: BTreeMap::new(),
                is_root: true,
                dev: false,
                optional: false,
            }],
        };
        for (name, version) in nodes {
            let index = tree.nodes.len();
            tree.nodes.push(Node {
                name: (*name).to_owned(),
                version: Version::parse(version).unwrap(),
                manifest: serde_json::Value::Object(serde_json::Map::new()),
                resolved: None,
                integrity: None,
                parent: Some(0),
                children: BTreeMap::new(),
                edges_out: BTreeMap::new(),
                is_root: false,
                dev: false,
                optional: false,
            });
            tree.nodes[0].children.insert((*name).to_owned(), index);
        }
        tree
    }

    /// No names drops every pin: the whole tree re-picks.
    #[test]
    fn no_names_drops_every_pin() {
        let lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x","dependencies":{"ms":"^2.1.0"}},
                "node_modules/ms":{"version":"2.1.3"},
                "node_modules/a":{"version":"1.0.0"}}}"#,
        );
        assert!(pins(&lock, &[]).is_empty());
    }

    /// Naming one package drops only its pin; the rest survive.
    #[test]
    fn naming_one_package_drops_only_its_pin() {
        let lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x","dependencies":{"ms":"^2.1.0","a":"^1.0.0"}},
                "node_modules/ms":{"version":"2.1.3"},
                "node_modules/a":{"version":"1.0.0"}}}"#,
        );
        assert_eq!(
            pins(&lock, &["ms".to_owned()]),
            vec![("a".to_owned(), "1.0.0".to_owned())]
        );
    }

    /// A name with no pin is a no-op on the pin set, not an error.
    #[test]
    fn a_name_with_no_pin_changes_nothing() {
        let lock = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x"},
                "node_modules/ms":{"version":"2.1.3"}}}"#,
        );
        assert_eq!(
            pins(&lock, &["nonexistent".to_owned()]),
            vec![("ms".to_owned(), "2.1.3".to_owned())]
        );
    }

    /// A version that moved is reported with both ends; one that did not is
    /// not reported at all.
    #[test]
    fn a_moved_version_is_reported_and_an_unmoved_one_is_not() {
        let before = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x"},
                "node_modules/ms":{"version":"2.1.0"},
                "node_modules/a":{"version":"1.0.0"}}}"#,
        );
        let tree = tree_of(&[("ms", "2.1.3"), ("a", "1.0.0")]);
        let changes = changes(&before, &tree);
        assert_eq!(
            changes,
            vec![Changed {
                name: "ms".to_owned(),
                from: Some("2.1.0".to_owned()),
                to: "2.1.3".to_owned(),
            }],
            "only ms moved, and it carries both versions"
        );
        assert_eq!(changes[0].describe(), "ms 2.1.0 -> 2.1.3");
    }

    /// A package the lockfile never held is reported as new.
    #[test]
    fn a_new_package_is_reported_as_new() {
        let before = lock(r#"{"lockfileVersion":3,"packages":{"":{"name":"x"}}}"#);
        let tree = tree_of(&[("ms", "2.1.3")]);
        let changes = changes(&before, &tree);
        assert_eq!(
            changes,
            vec![Changed {
                name: "ms".to_owned(),
                from: None,
                to: "2.1.3".to_owned(),
            }]
        );
        assert_eq!(changes[0].describe(), "ms (new) -> 2.1.3");
    }

    /// Nothing moved: the report is empty, which is what lets the caller skip
    /// the write and leave the file byte-identical.
    #[test]
    fn an_unchanged_tree_reports_nothing() {
        let before = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x"},
                "node_modules/ms":{"version":"2.1.3"}}}"#,
        );
        let tree = tree_of(&[("ms", "2.1.3")]);
        let report = report(
            &before,
            &tree,
            &manifest(r#"{"name":"x","dependencies":{"ms":"^2.1.0"}}"#),
            &[],
        );
        assert!(report.is_empty());
        assert!(report.absent.is_empty());
    }

    /// A requested name that is not a dependency is reported, not resolved.
    #[test]
    fn a_requested_name_that_is_not_a_dependency_is_absent() {
        let parsed = manifest(r#"{"name":"x","dependencies":{"ms":"^2.1.0"}}"#);
        assert_eq!(
            absent(&parsed, &["left-pad".to_owned()]),
            vec!["left-pad".to_owned()]
        );
        assert!(absent(&parsed, &["ms".to_owned()]).is_empty());
        // A dev dependency counts as a dependency.
        let parsed = manifest(r#"{"name":"x","devDependencies":{"typescript":"^5.0.0"}}"#);
        assert!(absent(&parsed, &["typescript".to_owned()]).is_empty());
    }

    /// A nested duplicate does not read as a change: the shallowest version
    /// is the one compared.
    #[test]
    fn a_nested_duplicate_is_not_a_change() {
        let before = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x"},
                "node_modules/b":{"version":"2.0.0"},
                "node_modules/a/node_modules/b":{"version":"1.0.0"}}}"#,
        );
        let tree = tree_of(&[("b", "2.0.0"), ("a", "1.0.0")]);
        assert!(
            changes(&before, &tree).iter().all(|c| c.name != "b"),
            "b's hoisted version is unchanged"
        );
    }

    fn manifest(text: &str) -> crate::manifest::Manifest {
        crate::manifest::Manifest::parse(text.as_bytes()).expect("a manifest")
    }
}
