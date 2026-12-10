//! Differential test: oam_pkg::spec against npm-package-arg and
//! validate-npm-package-name.
//!
//! `fixtures/spec.json` holds what the real libraries answered for a table
//! of package names, command-line arguments and `package.json` entries, on
//! both path conventions (see `fixtures/generate.cjs`). Every row is
//! replayed here. The test reads only the checked-in JSON.
//!
//! Disagreements that are deliberate stay in the table and are named in
//! `KNOWN_DIVERGENCES`; the test fails if that list and the actual set of
//! disagreements differ in either direction.

use oam_pkg::semver::{Range, Version};
use oam_pkg::spec::{
    GitFragmentProblem, Platform, Spec, SpecError, SpecKind, registry_path, scope_of, validate_name,
};
use serde_json::{Value, json};

/// Rows where oam and npm-package-arg disagree on purpose, as `table:key`.
///
/// The first four are one upstream accident. hosted-git-info looks a URL's
/// host name up in a plain JavaScript object, so a host called `constructor`
/// or `__proto__` finds an inherited property instead of nothing, and the
/// library then dies with a `TypeError` on what it found. oam has no such
/// lookup: these are ordinary remote URLs.
///
/// The last two follow from oam giving `workspace:` a kind of its own, where
/// npm-package-arg rejects the scheme. An alias of a workspace spec is
/// therefore refused as an alias of something that is not a registry
/// package (and the error says "workspace"), not as an unsupported URL. A
/// plain workspace spec needs no entry: the test compares that kind against
/// npm's unsupported-scheme error directly.
const KNOWN_DIVERGENCES: &[&str] = &[
    "args:posix:\"https://constructor/x\"",
    "args:win32:\"https://constructor/x\"",
    "args:posix:\"foo@https://__proto__/x\"",
    "args:win32:\"foo@https://__proto__/x\"",
    "args:posix:\"foo@npm:bar@workspace:*\"",
    "args:win32:\"foo@npm:bar@workspace:*\"",
];

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/spec.json")).expect("spec.json is JSON")
}

fn rows<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key]
        .as_array()
        .unwrap_or_else(|| panic!("fixture has no array {key:?}"))
}

fn text(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("expected a string, got {value}"))
}

fn assert_only_known(table: &str, mut mismatches: Vec<String>, checked: usize) {
    let mut known: Vec<String> = KNOWN_DIVERGENCES
        .iter()
        .filter(|key| key.split(':').next() == Some(table))
        .map(|key| (*key).to_owned())
        .collect();
    known.sort();
    let mut keys: Vec<String> = mismatches
        .iter()
        .map(|m| m.split(" => ").next().unwrap_or(m).to_owned())
        .collect();
    keys.sort();
    mismatches.sort();
    assert!(
        keys == known,
        "{table}: {} of {checked} rows disagree with npm, {} are known divergences.\n{}",
        mismatches.len(),
        known.len(),
        mismatches
            .iter()
            .take(60)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn names_validate_as_npm_validates_them() {
    let fixture = fixture();
    let rows = rows(&fixture, "names");
    assert!(rows.len() >= 120, "table shrank to {}", rows.len());
    let mut mismatches = Vec::new();
    let (mut new_names, mut legacy_names, mut invalid_names) = (0, 0, 0);
    for row in rows {
        let name = text(&row["name"]);
        let validation = validate_name(name);
        let messages = |problems: &[oam_pkg::spec::NameProblem]| {
            problems.iter().map(ToString::to_string).collect::<Vec<_>>()
        };
        let actual = json!({
            "name": name,
            "validForNewPackages": validation.valid_as_new_name(),
            "validForOldPackages": validation.valid_for_install(),
            "errors": messages(validation.errors()),
            "warnings": messages(validation.warnings()),
        });
        match (
            validation.valid_as_new_name(),
            validation.valid_for_install(),
        ) {
            (true, _) => new_names += 1,
            (false, true) => legacy_names += 1,
            (false, false) => invalid_names += 1,
        }
        if &actual != row {
            mismatches.push(format!("names:{name:?} => oam {actual}, npm {row}"));
        }
    }
    assert!(new_names >= 15 && legacy_names >= 15 && invalid_names >= 40);
    assert_only_known("names", mismatches, rows.len());
}

/// A spec in the shape the generator records npm-package-arg's result in.
fn describe(spec: &Spec) -> Value {
    let name = spec.name();
    let mut out = json!({
        "type": spec.kind().name(),
        "name": name,
        "scope": name.and_then(scope_of),
        "escapedName": name.map(registry_path),
        "rawSpec": spec.raw_spec(),
        "registry": spec.kind().is_registry(),
    });
    assert_eq!(spec.scope(), name.and_then(scope_of));
    assert_eq!(spec.escaped_name(), name.map(registry_path));
    match spec.kind() {
        SpecKind::Version(version) => {
            let fetch = spec.fetch_spec().expect("registry specs have a fetch spec");
            assert_eq!(Version::parse_loose(fetch).as_ref(), Ok(version));
            out["fetchSpec"] = json!(fetch);
        }
        SpecKind::Range(range) => {
            let fetch = spec.fetch_spec().expect("registry specs have a fetch spec");
            assert_eq!(range.raw(), fetch);
            assert!(Range::parse_with(fetch, range.options()).is_ok());
            out["fetchSpec"] = json!(fetch);
        }
        SpecKind::Tag(tag) => {
            assert_eq!(spec.fetch_spec(), Some(tag.as_str()));
            out["fetchSpec"] = json!(tag);
        }
        SpecKind::Alias(inner) => {
            assert_eq!(spec.fetch_spec(), None);
            out["subSpec"] = describe(inner);
        }
        SpecKind::Git(git) => {
            assert_eq!(git.raw, spec.raw_spec());
            out["gitCommittish"] = json!(git.committish);
            out["gitRange"] = json!(git.range);
            out["gitSubdir"] = json!(git.subdir);
            out["hosted"] = json!(git.host.map(|host| host.as_str()));
        }
        SpecKind::Remote { url: raw }
        | SpecKind::File { path: raw }
        | SpecKind::Directory { path: raw } => {
            assert_eq!(raw, spec.raw_spec());
        }
        // npm has no workspace protocol: npm-package-arg reports the scheme
        // as unsupported. oam names the kind instead, so it is compared
        // against that error.
        SpecKind::Workspace { spec: raw } => {
            assert_eq!(raw, spec.raw_spec());
            return unsupported("workspace:", raw);
        }
    }
    out
}

fn unsupported(protocol: &str, spec: &str) -> Value {
    json!({"error": {
        "code": "EUNSUPPORTEDPROTOCOL",
        "message": format!("Unsupported URL Type \"{protocol}\": {spec}"),
    }})
}

/// An error in the shape the generator records a thrown error in: npm's
/// code (or the JavaScript error class) and npm's message.
fn describe_error(error: &SpecError) -> Value {
    let (code, message) = match error {
        SpecError::InvalidPackageName {
            name,
            raw,
            problems,
        } => (
            "EINVALIDPACKAGENAME",
            format!(
                "Invalid package name \"{name}\" of package \"{raw}\": {}.",
                problems
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        ),
        SpecError::InvalidTagName { tag, raw } => (
            "EINVALIDTAGNAME",
            format!(
                "Invalid tag name \"{tag}\" of package \"{raw}\": Tags may not have any characters that encodeURIComponent encodes."
            ),
        ),
        SpecError::UnsupportedProtocol { protocol, spec } => return unsupported(protocol, spec),
        SpecError::InvalidUrl { .. } => ("ERR_INVALID_URL", "Invalid URL".to_owned()),
        SpecError::NestedAlias { .. } => ("Error", "nested aliases not supported".to_owned()),
        SpecError::AliasNotRegistry { .. } => {
            ("Error", "aliases only work for registry deps".to_owned())
        }
        SpecError::AliasWithoutName { .. } => ("Error", "aliases must have a name".to_owned()),
        SpecError::GitFragment {
            problem: GitFragmentProblem::MalformedEscape,
            ..
        } => ("URIError", "URI malformed".to_owned()),
        SpecError::GitFragment { problem, .. } => ("Error", problem.to_string()),
    };
    json!({"error": {"code": code, "message": message}})
}

fn outcome(result: Result<Spec, SpecError>) -> Value {
    match result {
        Ok(spec) => describe(&spec),
        Err(error) => {
            // Every error says what it is about.
            assert!(!error.to_string().is_empty());
            describe_error(&error)
        }
    }
}

const PLATFORMS: [(&str, Platform); 2] = [("posix", Platform::Posix), ("win32", Platform::Windows)];

#[test]
fn arguments_classify_as_npm_classifies_them() {
    let fixture = fixture();
    let rows = rows(&fixture, "args");
    assert!(rows.len() >= 450, "table shrank to {}", rows.len());
    let mut mismatches = Vec::new();
    let mut kinds = std::collections::BTreeMap::<String, usize>::new();
    for row in rows {
        let arg = text(&row["arg"]);
        for (key, platform) in PLATFORMS {
            let result = Spec::parse(arg, platform);
            if let Ok(spec) = &result {
                assert_eq!(spec.raw(), arg);
                *kinds.entry(spec.kind().name().to_owned()).or_default() += 1;
            } else {
                *kinds.entry("error".to_owned()).or_default() += 1;
            }
            let actual = outcome(result);
            if actual != row[key] {
                mismatches.push(format!(
                    "args:{key}:{arg:?} => oam {actual}, npm {}",
                    row[key]
                ));
            }
        }
    }
    // Every kind is exercised, not just reachable.
    for kind in [
        "version",
        "range",
        "tag",
        "alias",
        "git",
        "remote",
        "file",
        "directory",
        "workspace",
        "error",
    ] {
        assert!(
            kinds.get(kind).copied().unwrap_or(0) >= 10,
            "only {:?} rows of kind {kind}",
            kinds.get(kind)
        );
    }
    assert_only_known("args", mismatches, rows.len() * 2);
}

#[test]
fn package_json_entries_classify_as_npm_classifies_them() {
    let fixture = fixture();
    let rows = rows(&fixture, "resolve");
    assert!(rows.len() >= 70, "table shrank to {}", rows.len());
    let mut mismatches = Vec::new();
    for row in rows {
        let name = text(&row["name"]);
        let spec = text(&row["spec"]);
        for (key, platform) in PLATFORMS {
            let actual = outcome(Spec::resolve(name, spec, platform));
            if actual != row[key] {
                mismatches.push(format!(
                    "resolve:{key}:{name:?}@{spec:?} => oam {actual}, npm {}",
                    row[key]
                ));
            }
        }
    }
    assert_only_known("resolve", mismatches, rows.len() * 2);
}

#[test]
fn the_fixture_names_its_oracle() {
    let fixture = fixture();
    let generator = &fixture["generator"];
    for key in [
        "node",
        "npm",
        "npm-package-arg",
        "validate-npm-package-name",
        "hosted-git-info",
    ] {
        assert!(
            generator[key].as_str().is_some_and(|v| !v.is_empty()),
            "generator.{key} missing"
        );
    }
}
