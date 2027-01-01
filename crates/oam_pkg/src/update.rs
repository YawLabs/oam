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

use std::collections::BTreeMap;

use crate::lockdoc::{LockDoc, package_name_of_key};
use crate::plan::lockfile_pins;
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
pub fn pins(lock: &LockDoc, names: &[String]) -> Vec<crate::resolve::Pin> {
    let all = lockfile_pins(lock);
    if names.is_empty() {
        return Vec::new();
    }
    all.into_iter()
        .filter(|pin| !names.iter().any(|wanted| wanted == &pin.name))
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

/// The version `before` holds for each non-root `packages` key.
///
/// npm's lockfile key order is flat collation, not depth-first: a nested
/// duplicate's key (`node_modules/a/node_modules/b`) can precede the hoisted
/// one (`node_modules/b`), so the comparison is keyed by the full key rather
/// than by name.
fn versions_by_key(lock: &LockDoc) -> BTreeMap<String, String> {
    let mut versions: BTreeMap<String, String> = BTreeMap::new();
    for key in lock.keys() {
        if key.is_empty() {
            continue;
        }
        let Some(entry) = lock.get(key) else { continue };
        if let Some(version) = entry.version() {
            versions.insert(key.to_owned(), version.to_owned());
        }
    }
    versions
}

/// The shallowest entry `lock` holds for each package name, as
/// `(depth, version)`; a tie on depth goes to the lexicographically first key.
///
/// Used only when the tree has moved a package to a slot the lockfile did not
/// record under the same key (a hoisted/nested reshuffle): the old version the
/// report shows is the shallowest copy's. The depth is the count of
/// `node_modules` segments, so a hoisted copy (`"node_modules/b"`, depth 1)
/// wins over a nested one (`"node_modules/a/node_modules/b"`, depth 2) even
/// when the nested key sorts first in the file.
fn shallowest_by_name(lock: &LockDoc) -> BTreeMap<String, (usize, String)> {
    let mut entries: Vec<(usize, String, String, String)> = Vec::new();
    for key in lock.keys() {
        let Some(entry) = lock.get(key) else { continue };
        let Some(name) = package_name_of_key(key) else {
            continue;
        };
        let Some(version) = entry.version() else {
            continue;
        };
        let depth = key.matches("node_modules").count();
        entries.push((depth, key.to_owned(), name.to_owned(), version.to_owned()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut out: BTreeMap<String, (usize, String)> = BTreeMap::new();
    for (depth, _key, name, version) in entries {
        out.entry(name).or_insert((depth, version));
    }
    out
}

/// Compares the lockfile as it was against the tree as it now is, and reports
/// every package whose version moved.
///
/// `before` is the lockfile read from disk before the resolve; `tree` is what
/// the resolver produced. Both are read-only here, so a caller can build the
/// report before deciding whether to write.
///
/// A live node is matched first by its full key, so a nested duplicate is
/// compared against its own entry and not read as a change just because the
/// shallowest copy of the name holds a different version. When the key is
/// new (a copy moved slot), the shallowest old entry for the name decides
/// whether anything moved at all.
pub fn changes(before: &LockDoc, tree: &Tree) -> Vec<Changed> {
    let old_by_key = versions_by_key(before);
    let old_shallowest_by_name = shallowest_by_name(before);
    let mut changes: Vec<Changed> = Vec::new();
    for index in tree.live() {
        let node = &tree.nodes[index];
        if node.is_root {
            continue;
        }
        let key = node.key(&tree.nodes);
        let now = node.version.to_string();
        if old_by_key.get(&key) == Some(&now) {
            continue;
        }
        if let Some(old) = old_by_key.get(&key) {
            changes.push(Changed {
                name: node.name.clone(),
                from: Some(old.clone()),
                to: now,
            });
            continue;
        }
        match old_shallowest_by_name.get(&node.name) {
            Some((_, old)) if *old == now => {}
            Some((_, old)) => changes.push(Changed {
                name: node.name.clone(),
                from: Some(old.clone()),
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
            skipped: Vec::new(),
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

    /// A tree holding both copies of a duplicate: a hoisted `(name, version)`
    /// at the top and a nested one under `parent` (`parent@1.0.0`).
    fn duplicate_tree_of(hoisted: (&str, &str), parent: &str, nested: (&str, &str)) -> Tree {
        use crate::resolve::Node;
        use crate::semver::Version;
        use std::collections::BTreeMap;
        let mut tree = tree_of(&[hoisted, (parent, "1.0.0")]);
        let parent_index = tree.nodes[0].children[parent];
        let index = tree.nodes.len();
        tree.nodes.push(Node {
            name: nested.0.to_owned(),
            version: Version::parse(nested.1).unwrap(),
            manifest: serde_json::Value::Object(serde_json::Map::new()),
            resolved: None,
            integrity: None,
            parent: Some(parent_index),
            children: BTreeMap::new(),
            edges_out: BTreeMap::new(),
            is_root: false,
            dev: false,
            optional: false,
        });
        tree.nodes[parent_index]
            .children
            .insert(nested.0.to_owned(), index);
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
            vec![crate::resolve::Pin::new("a", "1.0.0")]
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
            vec![crate::resolve::Pin::new("ms", "2.1.3")]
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

    /// A nested duplicate does not read as a change: the lockfile's key order
    /// is flat collation, so the nested key (`node_modules/a/node_modules/b`)
    /// comes BEFORE the hoisted one (`node_modules/b`). Comparing by name
    /// would pair the tree's hoisted `b@2` with the nested `b@1` and report a
    /// phantom change; comparing by full key matches each entry to its own slot.
    #[test]
    fn a_nested_duplicate_is_not_a_change() {
        let before = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x"},
                "node_modules/a/node_modules/b":{"version":"1.0.0"},
                "node_modules/b":{"version":"2.0.0"}}}"#,
        );
        let tree = tree_of(&[("b", "2.0.0"), ("a", "1.0.0")]);
        assert!(
            changes(&before, &tree).iter().all(|c| c.name != "b"),
            "b's hoisted version is unchanged"
        );
    }

    /// Two copies of the same name with DIFFERENT versions, both in the tree
    /// at the slots the lockfile records, report nothing -- neither is a move.
    #[test]
    fn a_nested_duplicate_with_a_different_version_is_not_a_change() {
        let before = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x"},
                "node_modules/a":{"version":"1.0.0"},
                "node_modules/a/node_modules/b":{"version":"1.0.0"},
                "node_modules/b":{"version":"2.0.0"}}}"#,
        );
        let tree = duplicate_tree_of(("b", "2.0.0"), "a", ("b", "1.0.0"));
        assert!(
            changes(&before, &tree).is_empty(),
            "both copies stayed in their slots: {:?}",
            changes(&before, &tree)
        );
    }

    /// The nested copy moved to a different version: only the nested slot is
    /// reported, with its own previous version -- not the hoisted copy's.
    #[test]
    fn a_nested_duplicate_that_moved_reports_its_own_previous_version() {
        let before = lock(
            r#"{"lockfileVersion":3,"packages":{
                "":{"name":"x"},
                "node_modules/a":{"version":"1.0.0"},
                "node_modules/a/node_modules/b":{"version":"1.0.0"},
                "node_modules/b":{"version":"2.0.0"}}}"#,
        );
        let tree = duplicate_tree_of(("b", "2.0.0"), "a", ("b", "1.5.0"));
        assert_eq!(
            changes(&before, &tree),
            vec![Changed {
                name: "b".to_owned(),
                from: Some("1.0.0".to_owned()),
                to: "1.5.0".to_owned(),
            }]
        );
    }

    fn manifest(text: &str) -> crate::manifest::Manifest {
        crate::manifest::Manifest::parse(text.as_bytes()).expect("a manifest")
    }
}
