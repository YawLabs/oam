//! Writing one `packages` entry from a picked manifest.
//!
//! This is npm's `metaFromNode` (arborist's `shrinkwrap.js`): given a package's
//! manifest and where it is going, which fields the lockfile entry holds. It is
//! the writer half of `oam add` -- the resolver decides *where* a package goes,
//! this decides what is recorded about it.
//!
//! # Which fields, and why only these
//!
//! npm copies a fixed list out of the manifest (`pkgMetaKeys`) and drops
//! anything falsey or empty:
//!
//! ```text
//! version dependencies peerDependencies peerDependenciesMeta
//! optionalDependencies bundleDependencies acceptDependencies funding engines
//! os cpu libc _integrity license hasInstallScript bin deprecated workspaces
//! ```
//!
//! `_integrity` is written as `integrity` (the leading underscore is npm's
//! private-manifest convention and is stripped on the way out). A `license`
//! object with a `type` is reduced to that type string.
//!
//! Everything else in a manifest -- `scripts`, `main`, `exports`, `readme`,
//! `devDependencies` -- is deliberately NOT in a lockfile entry. A lockfile
//! records what an installer needs to reproduce the tree, and a package's own
//! `devDependencies` are never installed for a dependency (which is also why
//! [`EntryFlags::dev`] is about *edges into* the package, not its own manifest).
//! The one exception is the root entry, which does carry `devDependencies`
//! because the project's own dev deps are what gets installed.
//!
//! # `name`
//!
//! Written only when it cannot be derived from the key: the root entry always,
//! and a key whose directory differs from the manifest's `name` -- an alias
//! shape, which the resolver refuses today -- writes the real name because
//! npm's entry format requires it. A normal `node_modules/lodash` entry does
//! not repeat `"name": "lodash"` -- npm omits it, and a lockfile that adds it
//! is one npm rewrites on the next install.
//!
//! # `peerDependenciesMeta`
//!
//! [`optional_peer`] is the single reading of npm's
//! `peerDependenciesMeta: { name: { optional: true } }` shared by the
//! resolver and the removal flag walk.
//!
//! # Flags
//!
//! `extraneous` is exclusive: when set it is the only flag written. Otherwise
//! `peer`, `dev` and `optional` are independent, and `devOptional` is written
//! only when neither `dev` nor `optional` is -- it means "dev *or* optional,
//! but neither alone", the overlap. The reasoning behind the flags themselves
//! is in [`crate::remove`], which computes them.

use serde_json::{Map, Value};

/// The manifest fields npm copies into a lockfile entry, in npm's order.
///
/// The order does not reach the file (the writer sorts every object), but it
/// is kept as npm's so a field added upstream is easy to place.
pub const PKG_META_KEYS: [&str; 18] = [
    "version",
    "dependencies",
    "peerDependencies",
    "peerDependenciesMeta",
    "optionalDependencies",
    "bundleDependencies",
    "acceptDependencies",
    "funding",
    "engines",
    "os",
    "cpu",
    "libc",
    "_integrity",
    "license",
    "hasInstallScript",
    "bin",
    "deprecated",
    "workspaces",
];

/// The node-level fields npm writes after the manifest ones, each only when
/// truthy: `integrity`, `inBundle`, `hasInstallScript`.
///
/// Written by hand rather than driven by a loop, because the three come from
/// different places: `hasInstallScript` is copied from the manifest (the
/// abbreviated packument carries it, so a registry that set it is already
/// covered by the manifest pass), `inBundle` from [`EntryInput::in_bundle`],
/// and `integrity` from [`EntryInput::integrity`]. The list is public because
/// it is part of npm's format that a caller reimplementing an entry needs.
pub const NODE_META_KEYS: [&str; 3] = ["integrity", "inBundle", "hasInstallScript"];

/// The dependency flags of the node being written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EntryFlags {
    /// Reachable only through `devDependencies`.
    pub dev: bool,
    /// Reachable only through `optionalDependencies`.
    pub optional: bool,
    /// Reachable through both a dev and an optional path, and no production
    /// path: written only when neither [`Self::dev`] nor [`Self::optional`] is.
    pub dev_optional: bool,
    /// Reachable only as a peer dependency.
    pub peer: bool,
    /// In the tree but reachable from nothing: written alone.
    pub extraneous: bool,
}

/// A package as the lockfile should record it.
#[derive(Debug, Clone)]
pub struct EntryInput<'a> {
    /// The `packages` key the entry goes under (`""` for the root,
    /// `node_modules/lodash`, `node_modules/a/node_modules/b`).
    pub key: &'a str,
    /// The package's manifest, as the registry served it (or the project's
    /// own `package.json` for the root).
    pub manifest: &'a Value,
    /// The manifest's `name`, when it has one.
    pub name: Option<&'a str>,
    /// `dist.integrity` from the packument, if there was one.
    pub integrity: Option<&'a str>,
    /// `dist.tarball`, the URL an installer fetches.
    pub resolved: Option<&'a str>,
    /// Whether this package ships inside its parent's tarball
    /// (`bundleDependencies`), which is a fact about the parent's tarball that
    /// only the resolver knows. Written only when true; the lockfile corpus
    /// holds five such entries, all nested inside a bundled parent.
    pub in_bundle: bool,
    /// Whether this is a top node, i.e. the root or a workspace: the only
    /// nodes whose own `devDependencies` are recorded.
    pub is_top: bool,
    /// The dependency flags computed for this node.
    pub flags: EntryFlags,
}

/// The entry npm would write for `input`, as a JSON object.
///
/// Field order here is the order of insertion and is not meaningful: a caller
/// writing through [`crate::lockdoc`] gets npm's canonical order, and the
/// lockfile's own writer sorts every object at serialization time.
///
/// The result is what [`crate::lockdoc::LockDoc::set_value`] takes, so a
/// caller can hand it straight over -- including the root entry, which
/// `set_value` accepts and `insert_value` does not.
pub fn entry(input: &EntryInput<'_>) -> Map<String, Value> {
    let mut meta = Map::new();

    // 1. The manifest fields, in npm's order, falsey and empty dropped.
    for key in PKG_META_KEYS {
        let Some(value) = input.manifest.get(key) else {
            continue;
        };
        let Some(value) = meta_field(key, value) else {
            continue;
        };
        // `_integrity` is npm's private spelling; the lockfile uses `integrity`.
        let out_key = key.strip_prefix('_').unwrap_or(key);
        meta.insert(out_key.to_owned(), value);
    }

    // 2. The root's (and a workspace's) own devDependencies.
    if input.is_top
        && let Some(dev) = input.manifest.get("devDependencies")
        && let Some(dev) = meta_field("devDependencies", dev)
    {
        meta.insert("devDependencies".to_owned(), dev);
    }

    // 3. `name`, only when the key cannot supply it.
    if let Some(name) = input.name
        && needs_name(input.key, name)
    {
        meta.insert("name".to_owned(), Value::String(name.to_owned()));
    }

    // 4. Node-level metadata, each only when truthy.
    //
    // `hasInstallScript` is NOT re-derived here: the abbreviated packument
    // carries it (the corpus holds three entries), so step 1 already copied it
    // when the registry set it. npm re-derives it from `scripts` for a
    // registry that did not, which needs the full packument.
    if let Some(integrity) = input.integrity {
        meta.insert("integrity".to_owned(), Value::String(integrity.to_owned()));
    }
    if input.in_bundle {
        meta.insert("inBundle".to_owned(), Value::Bool(true));
    }

    // 5. `resolved`: the tarball an installer fetches. Not written for a
    //    registry dependency that has no `dist.tarball`, which npm treats as
    //    an invalid manifest rather than writing an entry with no source.
    if let Some(resolved) = input.resolved {
        meta.insert("resolved".to_owned(), Value::String(resolved.to_owned()));
    }

    // 6. The flags, with `extraneous` exclusive.
    let flags = input.flags;
    if flags.extraneous {
        meta.insert("extraneous".to_owned(), Value::Bool(true));
    } else {
        if flags.peer {
            meta.insert("peer".to_owned(), Value::Bool(true));
        }
        if flags.dev {
            meta.insert("dev".to_owned(), Value::Bool(true));
        }
        if flags.optional {
            meta.insert("optional".to_owned(), Value::Bool(true));
        }
        if flags.dev_optional && !flags.dev && !flags.optional {
            meta.insert("devOptional".to_owned(), Value::Bool(true));
        }
    }

    meta
}

/// npm's `metaFieldFromPkg`: a falsey value or an empty object/array is not
/// written, and a `license` object carrying a `type` is reduced to that type.
///
/// The reduction is keyed on `license` alone, as npm's is (`key === 'license'
/// && typeof val === 'object' && val.type`): a `funding` object also carries a
/// `type` (`{"type": "github", "url": ...}`) and is written whole.
///
/// `true` is NOT falsey (npm's check is `if (val)`, and `true` is truthy), so
/// `hasInstallScript: true` survives while `hasInstallScript: false` does not.
fn meta_field(key: &str, value: &Value) -> Option<Value> {
    let kept = match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    };
    if !kept {
        return None;
    }
    // `license: { type: "MIT", url: ... }` is written as `"MIT"`.
    if key == "license"
        && let Value::Object(map) = value
        && let Some(Value::String(kind)) = map.get("type")
        && !kind.is_empty()
    {
        return Some(Value::String(kind.clone()));
    }
    Some(value.clone())
}

/// Whether an entry needs an explicit `name`, per npm: the root always, and
/// otherwise only when the manifest's name differs from the directory the key
/// names -- a key whose directory differs from the manifest's `name` is an
/// alias shape, which the resolver refuses today, and writes the real name
/// because npm's entry format requires it.
fn needs_name(key: &str, name: &str) -> bool {
    if key.is_empty() {
        return true;
    }
    match crate::lockdoc::package_name_of_key(key) {
        Some(dir) => dir != name,
        // A key that names no package directory (not a node_modules path)
        // cannot supply the name, so it has to be written.
        None => true,
    }
}

/// npm's `peerDependenciesMeta: { name: { optional: true } }`: the single
/// reading of that shape shared by the resolver and the removal flag walk.
///
/// True only when `meta` is an object, `meta[name]` is an object, and its
/// `optional` is boolean `true`. Anything else is false.
pub fn optional_peer(meta: Option<&serde_json::Value>, name: &str) -> bool {
    meta.and_then(serde_json::Value::as_object)
        .and_then(|map| map.get(name))
        .and_then(serde_json::Value::as_object)
        .and_then(|entry| entry.get("optional"))
        == Some(&Value::Bool(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn input<'a>(key: &'a str, manifest: &'a Value) -> EntryInput<'a> {
        EntryInput {
            key,
            manifest,
            name: manifest.get("name").and_then(Value::as_str),
            integrity: Some("sha512-abc"),
            resolved: Some("https://registry.npmjs.org/ms/-/ms-2.1.3.tgz"),
            in_bundle: false,
            is_top: false,
            flags: EntryFlags::default(),
        }
    }

    /// A plain dependency entry: what npm writes for `node_modules/ms`, which
    /// is the shape of every leaf in the lockfile corpus.
    #[test]
    fn a_plain_entry_matches_the_lockfile_corpus() {
        let manifest = json!({
            "name": "ms",
            "version": "2.1.3",
            "license": "MIT",
            "main": "./index.js",
            "scripts": { "test": "node test.js" }
        });
        let entry = entry(&input("node_modules/ms", &manifest));

        assert_eq!(entry.get("version").unwrap(), "2.1.3");
        assert_eq!(entry.get("license").unwrap(), "MIT");
        assert_eq!(entry.get("integrity").unwrap(), "sha512-abc");
        assert_eq!(
            entry.get("resolved").unwrap(),
            "https://registry.npmjs.org/ms/-/ms-2.1.3.tgz"
        );
        // `name` is derivable from the key, so npm omits it.
        assert!(!entry.contains_key("name"), "name must not be repeated");
        // Fields an installer does not need are not in a lockfile entry.
        for absent in ["main", "scripts", "devDependencies"] {
            assert!(!entry.contains_key(absent), "{absent} must not be copied");
        }
        // No flags set: no flag fields.
        for flag in ["dev", "optional", "devOptional", "peer", "extraneous"] {
            assert!(!entry.contains_key(flag), "{flag} must be absent");
        }
    }

    /// The root entry: it keeps `devDependencies` (a dependency's are never
    /// installed, the project's own are) and always carries `name`.
    #[test]
    fn the_root_entry_keeps_dev_dependencies_and_its_name() {
        let manifest = json!({
            "name": "fixture",
            "version": "1.0.0",
            "license": "MIT",
            "dependencies": { "ms": "^2.1.3" },
            "devDependencies": { "semver": "^7.5.0" },
            "scripts": { "test": "node test.js" }
        });
        let mut entry_input = input("", &manifest);
        entry_input.is_top = true;
        entry_input.resolved = None;
        entry_input.integrity = None;
        let entry = entry(&entry_input);

        assert_eq!(entry.get("name").unwrap(), "fixture");
        assert_eq!(entry.get("version").unwrap(), "1.0.0");
        assert!(entry.contains_key("dependencies"));
        assert!(entry.contains_key("devDependencies"));
        assert!(!entry.contains_key("scripts"));
        // No tarball for a project: no `resolved`.
        assert!(!entry.contains_key("resolved"));
    }

    /// A key whose directory differs from the manifest's `name` is an alias
    /// shape, which the resolver refuses today; the writer still writes the
    /// manifest's real name there because npm's entry format requires it.
    #[test]
    fn an_alias_entry_writes_the_real_name() {
        let manifest = json!({ "name": "other", "version": "1.0.0" });
        let written = entry(&input("node_modules/x", &manifest));
        assert_eq!(
            written.get("name").unwrap(),
            "other",
            "the alias's real name"
        );

        // And a normal entry does not, because the key already says it.
        let manifest = json!({ "name": "x", "version": "1.0.0" });
        let written = entry(&input("node_modules/x", &manifest));
        assert!(!written.contains_key("name"));
    }

    /// A scoped key keeps its scope whole, so `name` is not written for it.
    #[test]
    fn a_scoped_key_supplies_the_name() {
        let manifest = json!({ "name": "@types/node", "version": "20.0.0" });
        let written = entry(&input("node_modules/@types/node", &manifest));
        assert!(
            !written.contains_key("name"),
            "the scope and name match the key"
        );
        assert_eq!(written.get("version").unwrap(), "20.0.0");

        // A nested copy's name comes from its own last segment.
        let written = entry(&input("node_modules/a/node_modules/@types/node", &manifest));
        assert!(!written.contains_key("name"));
    }

    /// `extraneous` is exclusive: npm writes it alone, suppressing the rest.
    #[test]
    fn an_extraneous_entry_writes_only_that_flag() {
        let manifest = json!({ "name": "ms", "version": "2.1.3" });
        let mut entry_input = input("node_modules/ms", &manifest);
        entry_input.flags = EntryFlags {
            dev: true,
            optional: true,
            dev_optional: true,
            peer: true,
            extraneous: true,
        };
        let entry = entry(&entry_input);
        assert_eq!(entry.get("extraneous").unwrap(), true);
        for flag in ["dev", "optional", "devOptional", "peer"] {
            assert!(!entry.contains_key(flag), "{flag} must be suppressed");
        }
    }

    /// `devOptional` means dev OR optional and is suppressed by either alone;
    /// `dev` and `optional` are independent of each other.
    #[test]
    fn the_dev_optional_flag_follows_npms_rule() {
        let manifest = json!({ "name": "ms", "version": "2.1.3" });
        let with = |flags: EntryFlags| {
            let mut entry_input = input("node_modules/ms", &manifest);
            entry_input.flags = flags;
            entry(&entry_input)
        };

        // dev OR optional, neither alone: written.
        let e = with(EntryFlags {
            dev_optional: true,
            ..Default::default()
        });
        assert_eq!(e.get("devOptional").unwrap(), true);

        // dev alone suppresses it.
        let e = with(EntryFlags {
            dev: true,
            dev_optional: true,
            ..Default::default()
        });
        assert_eq!(e.get("dev").unwrap(), true);
        assert!(!e.contains_key("devOptional"));

        // optional alone suppresses it.
        let e = with(EntryFlags {
            optional: true,
            dev_optional: true,
            ..Default::default()
        });
        assert_eq!(e.get("optional").unwrap(), true);
        assert!(!e.contains_key("devOptional"));

        // dev and optional together are both written (they are not exclusive).
        let e = with(EntryFlags {
            dev: true,
            optional: true,
            ..Default::default()
        });
        assert_eq!(e.get("dev").unwrap(), true);
        assert_eq!(e.get("optional").unwrap(), true);
    }

    /// npm's `metaFieldFromPkg`: falsey and empty are dropped, and a `license`
    /// object is reduced to its `type`.
    #[test]
    fn empty_and_falsey_manifest_fields_are_dropped() {
        let manifest = json!({
            "name": "x",
            "version": "1.0.0",
            "engines": {},
            "os": [],
            "cpu": [],
            "bin": {},
            "deprecated": "",
            "funding": [],
            "hasInstallScript": false,
            "dependencies": { "ms": "^2.1.3" }
        });
        let entry = entry(&input("node_modules/x", &manifest));
        for absent in [
            "engines",
            "os",
            "cpu",
            "bin",
            "deprecated",
            "funding",
            "hasInstallScript",
        ] {
            assert!(
                !entry.contains_key(absent),
                "{absent} must be dropped when empty/falsey"
            );
        }
        // A non-empty map survives.
        assert!(entry.contains_key("dependencies"));
    }

    /// A `license` object is written as its `type`, which is what the corpus
    /// holds (`"license": "MIT"`, never the object).
    #[test]
    fn a_license_object_is_reduced_to_its_type() {
        let manifest = json!({
            "name": "x",
            "version": "1.0.0",
            "license": { "type": "ISC", "url": "https://example.test/license" }
        });
        let written = entry(&input("node_modules/x", &manifest));
        assert_eq!(written.get("license").unwrap(), "ISC");

        // A license object with no type passes through as given (npm only
        // reduces when `type` is present and truthy).
        let manifest = json!({
            "name": "x",
            "version": "1.0.0",
            "license": { "url": "https://example.test/license" }
        });
        let written = entry(&input("node_modules/x", &manifest));
        assert!(written.get("license").unwrap().is_object());
    }

    /// Only `license` is reduced: a `funding` object has a `type` too and is
    /// written whole, as the corpus holds it.
    #[test]
    fn a_funding_object_is_not_reduced_to_its_type() {
        let funding = json!({ "type": "opencollective", "url": "https://example.test/f" });
        let manifest = json!({ "name": "x", "version": "1.0.0", "funding": funding });
        let written = entry(&input("node_modules/x", &manifest));
        assert_eq!(written.get("funding"), Some(&funding));
    }

    /// `_integrity` is written as `integrity`, the underscore stripped.
    #[test]
    fn the_private_integrity_spelling_is_normalized() {
        let manifest = json!({
            "name": "x",
            "version": "1.0.0",
            "_integrity": "sha512-from-manifest"
        });
        let mut entry_input = input("node_modules/x", &manifest);
        // No dist integrity, so the manifest's own field is the source.
        entry_input.integrity = None;
        let entry = entry(&entry_input);
        assert_eq!(entry.get("integrity").unwrap(), "sha512-from-manifest");
        assert!(
            !entry.contains_key("_integrity"),
            "the underscore must be stripped"
        );
    }

    /// The node-level `integrity` wins over the manifest's, as npm's
    /// `nodeMetaKeys` pass runs after the manifest copy.
    #[test]
    fn the_dist_integrity_overwrites_the_manifest_one() {
        let manifest = json!({
            "name": "x",
            "version": "1.0.0",
            "_integrity": "sha512-from-manifest"
        });
        let entry = entry(&input("node_modules/x", &manifest));
        assert_eq!(entry.get("integrity").unwrap(), "sha512-abc");
    }

    /// A dependency's own `devDependencies` are never recorded: they are not
    /// installed, so putting them in the lockfile would describe a tree that
    /// does not exist.
    #[test]
    fn a_non_top_entry_drops_dev_dependencies() {
        let manifest = json!({
            "name": "x",
            "version": "1.0.0",
            "dependencies": { "a": "^1.0.0" },
            "devDependencies": { "typescript": "^5.0.0" }
        });
        let entry = entry(&input("node_modules/x", &manifest));
        assert!(entry.contains_key("dependencies"));
        assert!(!entry.contains_key("devDependencies"));
    }

    /// A key that is not a `node_modules` path cannot supply a name, so the
    /// name is written rather than left ambiguous.
    #[test]
    fn a_key_outside_node_modules_still_gets_a_name() {
        let manifest = json!({ "name": "local", "version": "0.0.1" });
        let entry = entry(&input("local", &manifest));
        assert_eq!(entry.get("name").unwrap(), "local");
    }

    /// `needs_name`: the root always; a nested or scoped key supplies the
    /// name when its package path matches; anything else needs it written.
    #[test]
    fn needs_name_follows_the_keys_package_path() {
        assert!(needs_name("", "root"));
        assert!(!needs_name("node_modules/ms", "ms"));
        assert!(needs_name("node_modules/x", "ms"));
        assert!(!needs_name("node_modules/@scope/bar", "@scope/bar"));
        assert!(!needs_name("node_modules/a/node_modules/b", "b"));
        assert!(!needs_name(
            "node_modules/a/node_modules/@scope/b",
            "@scope/b"
        ));
        assert!(needs_name("packages/app", "app"));
        assert!(needs_name("node_modules/.bin", ".bin"));
    }

    /// `optional_peer`: true only for a boolean `optional: true` in an object
    /// under the package's name in an object `peerDependenciesMeta`.
    #[test]
    fn optional_peer_reads_only_boolean_true() {
        let meta = json!({
            "a": { "optional": true },
            "b": { "optional": false },
            "c": { "optional": "true" },
            "d": { "optional": 1 },
            "e": {},
            "f": true
        });
        assert!(optional_peer(Some(&meta), "a"));
        assert!(!optional_peer(Some(&meta), "b"));
        assert!(!optional_peer(Some(&meta), "c"));
        assert!(!optional_peer(Some(&meta), "d"));
        assert!(!optional_peer(Some(&meta), "e"));
        assert!(!optional_peer(Some(&meta), "f"));
        assert!(!optional_peer(Some(&meta), "absent"));
        assert!(!optional_peer(Some(&json!(["a"])), "a"));
        assert!(!optional_peer(Some(&Value::Null), "a"));
        assert!(!optional_peer(None, "a"));
    }

    /// A bundled dependency is marked `inBundle`, which the corpus holds five
    /// times (all nested inside a `bundleDependencies` parent).
    #[test]
    fn a_bundled_package_is_marked_in_bundle() {
        let manifest = json!({ "name": "async", "version": "0.1.9" });
        let mut entry_input = input("node_modules/req/node_modules/async", &manifest);
        entry_input.in_bundle = true;
        entry_input.integrity = None;
        entry_input.resolved = None;
        let written = entry(&entry_input);
        assert_eq!(written.get("inBundle").unwrap(), true);

        // Not bundled: no field at all (npm writes flags only when true).
        let mut plain = input("node_modules/async", &manifest);
        plain.in_bundle = false;
        let written = entry(&plain);
        assert!(!written.contains_key("inBundle"));
    }
}
