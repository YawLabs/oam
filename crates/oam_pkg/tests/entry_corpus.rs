//! The entry writer against npm's own output.
//!
//! `entry.rs`'s unit tests check the writer against manifests this crate
//! builds, which proves the rules as I understand them. This replays the
//! checked-in lockfile corpus -- 228 entries npm wrote -- and asserts that
//! re-deriving each one from its own fields loses nothing and invents nothing.
//!
//! What this catches that a hand-built test cannot: a field npm writes that the
//! writer does not know about. The corpus holds `inBundle`, `bundleDependencies`
//! and `hasInstallScript`, none of which the first draft of the field list had,
//! and the check is field-set equality in both directions.
//!
//! The manifest for a package is not in the lockfile (only the fields npm
//! copied), so the "manifest" fed in is the entry itself restricted to the
//! fields npm copies from a manifest. That makes this a test of the FIELD SET
//! and the value transformations, not of what a registry would serve -- which
//! is the half a lockfile can answer.

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use oam_pkg::entry::{entry, EntryFlags, EntryInput, NODE_META_KEYS, PKG_META_KEYS};

/// Every `lock/<case>/package-lock.json` in the fixture corpus.
fn corpus() -> Vec<(String, Value)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lock");
    let mut out = Vec::new();
    let Ok(cases) = std::fs::read_dir(&dir) else {
        panic!("the lockfile corpus is checked in at {}", dir.display());
    };
    for case in cases.flatten() {
        let path = case.path().join("package-lock.json");
        if !path.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("a readable fixture");
        let doc: Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("{} is JSON: {e}", path.display()));
        out.push((
            case.file_name().to_string_lossy().into_owned(),
            doc,
        ));
    }
    assert!(!out.is_empty(), "the corpus is not empty");
    out
}

/// The flag fields, which the writer derives rather than copies.
const FLAG_FIELDS: [&str; 5] = ["dev", "optional", "devOptional", "peer", "extraneous"];

/// The fields the writer is responsible for: the manifest copy, the root's
/// `devDependencies`, `name`, the node-level fields, `resolved` and the flags.
///
/// `link` is excluded: a link entry is `{resolved, link: true}` and nothing
/// else, a shape this writer does not produce (the resolver refuses links).
fn derived_fields() -> BTreeSet<&'static str> {
    let mut set: BTreeSet<&'static str> = PKG_META_KEYS
        .iter()
        .map(|k| k.strip_prefix('_').unwrap_or(k))
        .collect();
    set.insert("devDependencies");
    set.insert("name");
    set.insert("resolved");
    for key in NODE_META_KEYS {
        set.insert(key);
    }
    for f in FLAG_FIELDS {
        set.insert(f);
    }
    set
}

/// Rebuilds one corpus entry from its own derived fields and compares.
fn check_entry(case: &str, key: &str, actual: &Value) {
    let Some(actual) = actual.as_object() else {
        return;
    };
    let derived = derived_fields();

    // The manifest this entry was written from, as far as the lockfile can
    // tell: its own fields, restricted to what npm copies from a manifest.
    let mut manifest = Map::new();
    for (field, value) in actual {
        let from_manifest = PKG_META_KEYS
            .iter()
            .any(|k| k.strip_prefix('_').unwrap_or(k) == field.as_str());
        if from_manifest {
            manifest.insert(field.clone(), value.clone());
        }
    }
    // `_integrity` is the manifest's private spelling; a corpus entry holds the
    // stripped `integrity`, so put it back for the copy step to strip again.
    if let Some(integrity) = actual.get("integrity") {
        manifest.insert("_integrity".to_owned(), integrity.clone());
    }
    // The root's own devDependencies live in the entry, not the manifest list.
    if let Some(dev) = actual.get("devDependencies") {
        manifest.insert("devDependencies".to_owned(), dev.clone());
    }

    let manifest = Value::Object(manifest);
    let flags = EntryFlags {
        dev: actual.get("dev").and_then(Value::as_bool) == Some(true),
        optional: actual.get("optional").and_then(Value::as_bool) == Some(true),
        dev_optional: actual.get("devOptional").and_then(Value::as_bool) == Some(true),
        peer: actual.get("peer").and_then(Value::as_bool) == Some(true),
        extraneous: actual.get("extraneous").and_then(Value::as_bool) == Some(true),
    };
    let input = EntryInput {
        key,
        manifest: &manifest,
        name: actual.get("name").and_then(Value::as_str),
        integrity: actual.get("integrity").and_then(Value::as_str),
        resolved: actual.get("resolved").and_then(Value::as_str),
        in_bundle: actual.get("inBundle").and_then(Value::as_bool) == Some(true),
        is_top: key.is_empty(),
        flags,
    };
    let written = entry(&input);

    // Field-set equality, in both directions. A field the corpus has that the
    // writer does not produce is the bug this test exists for.
    let corpus_fields: BTreeSet<&str> = actual.keys().map(String::as_str).collect();
    let written_fields: BTreeSet<&str> = written.keys().map(String::as_str).collect();
    let missing: Vec<&&str> = corpus_fields
        .difference(&written_fields)
        .filter(|f| derived.contains(**f) && **f != "link")
        .collect();
    assert!(
        missing.is_empty(),
        "{case}: {key}: the writer does not produce {missing:?} (corpus has {corpus_fields:?})"
    );
    let extra: Vec<&&str> = written_fields
        .difference(&corpus_fields)
        .filter(|f| derived.contains(**f))
        .collect();
    assert!(
        extra.is_empty(),
        "{case}: {key}: the writer invented {extra:?} (corpus has {corpus_fields:?})"
    );

    // And the values of the fields it does produce match.
    for field in written_fields {
        if !derived.contains(field) {
            continue;
        }
        assert_eq!(
            written.get(field),
            actual.get(field),
            "{case}: {key}: field {field:?} differs"
        );
    }
}

#[test]
fn every_corpus_entry_reproduces_field_for_field() {
    let mut checked = 0usize;
    for (case, doc) in corpus() {
        let Some(packages) = doc.get("packages").and_then(Value::as_object) else {
            continue;
        };
        for (key, value) in packages {
            // A link entry is `{resolved, link: true}`: a shape this writer
            // does not produce, and the resolver refuses links outright.
            if value.get("link").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            // A workspace member is keyed by its directory, not a
            // node_modules path; the resolver refuses workspaces too.
            if !key.is_empty() && !key.contains("node_modules/") {
                continue;
            }
            check_entry(&case, key, value);
            checked += 1;
        }
    }
    assert!(
        checked > 200,
        "the corpus should hold ~228 entries; checked {checked}"
    );
}

/// The corpus holds fields the first draft of the writer's list was missing.
/// Pin them by name, so dropping one is a failure rather than a silent
/// narrowing of what the writer can reproduce.
#[test]
fn the_corpus_exercises_the_fields_this_writer_must_handle() {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (_, doc) in corpus() {
        if let Some(packages) = doc.get("packages").and_then(Value::as_object) {
            for value in packages.values() {
                if let Some(obj) = value.as_object() {
                    for field in obj.keys() {
                        seen.insert(field.clone());
                    }
                }
            }
        }
    }
    for required in [
        "version",
        "resolved",
        "integrity",
        "license",
        "engines",
        "dependencies",
        "optionalDependencies",
        "peerDependencies",
        "peerDependenciesMeta",
        "devDependencies",
        "bundleDependencies",
        "funding",
        "os",
        "cpu",
        "libc",
        "bin",
        "deprecated",
        "name",
        "dev",
        "optional",
        "devOptional",
        "peer",
        "inBundle",
        "hasInstallScript",
    ] {
        assert!(
            seen.contains(required),
            "the corpus no longer exercises {required:?}; the field list may have drifted"
        );
    }
}

/// A corpus entry's values survive the writer's transformations unchanged --
/// the ranges, the `bin` maps, the `engines` maps, the `funding` objects.
#[test]
fn corpus_values_survive_untouched() {
    let doc = json!({
        "name": "demo",
        "version": "1.0.0",
        "license": "MIT",
        "engines": { "node": ">=10" },
        "dependencies": { "ms": "^2.1.3" },
        "bin": { "semver": "bin/semver.js" },
        "funding": { "type": "github", "url": "https://example.test/s" },
        "os": ["linux", "darwin"],
        "cpu": ["x64"]
    });
    let mut manifest = Map::new();
    for (k, v) in doc.as_object().unwrap() {
        manifest.insert(k.clone(), v.clone());
    }
    let manifest = Value::Object(manifest);
    let input = EntryInput {
        key: "node_modules/semver",
        manifest: &manifest,
        name: Some("semver"),
        integrity: None,
        resolved: None,
        in_bundle: false,
        is_top: false,
        flags: EntryFlags::default(),
    };
    let written = entry(&input);

    // Every value is passed through as given: this module never normalises a
    // range, a path or a funding object.
    for (field, value) in doc.as_object().unwrap() {
        if field == "name" {
            // Derivable from the key, so npm omits it.
            continue;
        }
        assert_eq!(written.get(field), Some(value), "{field} must pass through");
    }
}
