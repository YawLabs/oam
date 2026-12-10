//! Differential test: oam_pkg::semver against node-semver.
//!
//! `fixtures/semver.json` holds what the real node-semver answered for a
//! broad table of versions, ranges and pairs (see `fixtures/generate.cjs`,
//! which also records the library version). Every row is replayed here and
//! must match. The test reads only the checked-in JSON: neither node nor npm
//! is needed to run it.
//!
//! A row the implementation deliberately answers differently is not removed
//! from the table; it is named in `KNOWN_DIVERGENCES` with the reason, and
//! the test fails if that list and the actual set of disagreements ever
//! differ in either direction.

use std::cmp::Ordering;

use oam_pkg::semver::{
    Identifier, Options, Range, Version, VersionError, intersects, subset, valid_range,
};
use serde_json::Value;

/// Rows where oam and node-semver disagree on purpose, as `table:key`.
///
/// All of them are one corner: prerelease identifiers that are all digits
/// and at or above 2^53. node-semver compares those as doubles, and when two
/// different identifiers round to the same double it reports the versions
/// equal without looking at the identifiers after them -- which makes its
/// order non-transitive (`a == b`, `b == c`, `a < c`). oam compares the same
/// doubles but goes on to the next identifier, so that `Version::compare` is
/// a lawful ordering that `sort_by` can be given. No published version has
/// such an identifier.
const KNOWN_DIVERGENCES: &[&str] = &[
    "compare:1.2.3-0009007199254740993|1.2.3-9007199254740992.2",
    "compare:1.2.3-0009007199254740993|1.2.3-9007199254740993.1",
    "compare:1.2.3-9007199254740992.2|1.2.3-0009007199254740993",
    "compare:1.2.3-9007199254740992.2|1.2.3-9007199254740993",
    "compare:1.2.3-9007199254740992.2|1.2.3-9007199254740993.1",
    "compare:1.2.3-9007199254740992|1.2.3-9007199254740993.1",
    "compare:1.2.3-9007199254740993.1|1.2.3-0009007199254740993",
    "compare:1.2.3-9007199254740993.1|1.2.3-9007199254740992",
    "compare:1.2.3-9007199254740993.1|1.2.3-9007199254740992.2",
    "compare:1.2.3-9007199254740993|1.2.3-9007199254740992.2",
    "compareBuild:1.2.3-0009007199254740993|1.2.3-9007199254740992.2",
    "compareBuild:1.2.3-0009007199254740993|1.2.3-9007199254740993.1",
    "compareBuild:1.2.3-9007199254740992.2|1.2.3-0009007199254740993",
    "compareBuild:1.2.3-9007199254740992.2|1.2.3-9007199254740993",
    "compareBuild:1.2.3-9007199254740992.2|1.2.3-9007199254740993.1",
    "compareBuild:1.2.3-9007199254740992|1.2.3-9007199254740993.1",
    "compareBuild:1.2.3-9007199254740993.1|1.2.3-0009007199254740993",
    "compareBuild:1.2.3-9007199254740993.1|1.2.3-9007199254740992",
    "compareBuild:1.2.3-9007199254740993.1|1.2.3-9007199254740992.2",
    "compareBuild:1.2.3-9007199254740993|1.2.3-9007199254740992.2",
];

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/semver.json")).expect("semver.json is JSON")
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

fn strings(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("expected an array, got {value}"))
        .iter()
        .map(text)
        .collect()
}

/// The four option combinations, in the fixture's order.
fn option_sets(fixture: &Value) -> Vec<Options> {
    rows(fixture, "optionSets")
        .iter()
        .map(|set| Options {
            loose: set["loose"].as_bool().expect("loose"),
            include_prerelease: set["includePrerelease"]
                .as_bool()
                .expect("includePrerelease"),
        })
        .collect()
}

/// Fail with every disagreement listed, unless they are exactly the known
/// ones.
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
        "{table}: {} of {checked} rows disagree with node-semver, {} are known divergences.\n{}",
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

fn describe_version(result: &Result<Version, VersionError>) -> Value {
    match result {
        Ok(version) => serde_json::json!({
            "version": version.normalized(),
            "major": version.major(),
            "minor": version.minor(),
            "patch": version.patch(),
            "prerelease": version.prerelease().iter().map(|id| match id {
                Identifier::Numeric(n) => Value::from(*n),
                Identifier::Text(s) => Value::from(s.as_str()),
            }).collect::<Vec<_>>(),
            "build": version.build(),
        }),
        // node-semver's messages, one per kind of failure.
        Err(VersionError::TooLong { .. }) => {
            serde_json::json!({"error": "version is longer than 256 characters"})
        }
        Err(VersionError::Invalid { input }) => {
            serde_json::json!({"error": format!("Invalid Version: {input}")})
        }
        Err(VersionError::ComponentTooLarge { component, .. }) => {
            serde_json::json!({"error": format!("Invalid {component} version")})
        }
    }
}

#[test]
fn versions_parse_as_node_semver_parses_them() {
    let fixture = fixture();
    let rows = rows(&fixture, "versions");
    assert!(rows.len() >= 500, "table shrank to {}", rows.len());
    let mut mismatches = Vec::new();
    let mut valid = 0;
    for row in rows {
        let input = text(&row["input"]);
        for (mode, loose) in [("strict", false), ("loose", true)] {
            let actual = describe_version(&Version::parse_with(input, loose));
            if actual["version"].is_string() {
                valid += 1;
            }
            if actual != row[mode] {
                mismatches.push(format!(
                    "versions:{mode}:{input:?} => oam {actual}, node-semver {}",
                    row[mode]
                ));
            }
        }
    }
    assert!(valid >= 200, "only {valid} valid parses in the table");
    assert_only_known("versions", mismatches, rows.len() * 2);
}

#[test]
fn versions_print_back_to_themselves() {
    let fixture = fixture();
    for row in rows(&fixture, "versions") {
        let input = text(&row["input"]);
        for loose in [false, true] {
            let Ok(version) = Version::parse_with(input, loose) else {
                continue;
            };
            // Display keeps build metadata and re-parses to the same value.
            let printed = version.to_string();
            assert_eq!(
                Version::parse_loose(&printed).as_ref(),
                Ok(&version),
                "{input:?} printed as {printed:?}"
            );
            assert!(printed.starts_with(&version.normalized()));
        }
    }
}

fn sign(order: Ordering) -> char {
    match order {
        Ordering::Less => '<',
        Ordering::Equal => '=',
        Ordering::Greater => '>',
    }
}

#[test]
fn versions_order_as_node_semver_orders_them() {
    let fixture = fixture();
    let table = &fixture["compare"];
    let inputs = strings(&table["versions"]);
    assert!(inputs.len() >= 80, "table shrank to {}", inputs.len());
    let versions: Vec<Version> = inputs
        .iter()
        .map(|input| Version::parse_loose(input).unwrap_or_else(|e| panic!("{input:?}: {e}")))
        .collect();
    type Compare = fn(&Version, &Version) -> Ordering;
    let functions: [(&str, Compare); 2] = [
        ("compare", Version::compare),
        ("compareBuild", Version::compare_build),
    ];
    for (name, function) in functions {
        let expected = strings(&table[name]);
        let mut mismatches = Vec::new();
        for (i, a) in versions.iter().enumerate() {
            for (j, b) in versions.iter().enumerate() {
                let actual = sign(function(a, b));
                let wanted = expected[i].as_bytes()[j] as char;
                if actual != wanted {
                    mismatches.push(format!(
                        "{name}:{}|{} => oam {actual}, node-semver {wanted}",
                        inputs[i], inputs[j]
                    ));
                }
            }
        }
        assert_only_known(name, mismatches, versions.len() * versions.len());
    }
}

#[test]
fn compare_is_a_lawful_order() {
    // What the known divergences buy: sorting never sees an inconsistency.
    let fixture = fixture();
    let versions: Vec<Version> = strings(&fixture["compare"]["versions"])
        .iter()
        .filter_map(|input| Version::parse_loose(input).ok())
        .collect();
    for a in &versions {
        assert_eq!(a.compare(a), Ordering::Equal);
        for b in &versions {
            assert_eq!(a.compare(b), b.compare(a).reverse(), "{a} vs {b}");
            for c in &versions {
                if a.compare(b) != Ordering::Greater && b.compare(c) != Ordering::Greater {
                    assert_ne!(a.compare(c), Ordering::Greater, "{a} <= {b} <= {c}");
                }
            }
        }
    }
    let mut sorted = versions.clone();
    sorted.sort_by(Version::compare);
    for pair in sorted.windows(2) {
        assert_ne!(pair[0].compare(&pair[1]), Ordering::Greater);
    }
}

#[test]
fn ranges_desugar_as_node_semver_desugars_them() {
    let fixture = fixture();
    let options = option_sets(&fixture);
    let rows = rows(&fixture, "ranges");
    assert!(rows.len() >= 1200, "table shrank to {}", rows.len());
    let mut mismatches = Vec::new();
    let mut valid = 0;
    for row in rows {
        let input = text(&row["input"]);
        for (index, options) in options.iter().enumerate() {
            let expected = &row["parsed"][index];
            let parsed = Range::parse_with(input, *options);
            let actual = match &parsed {
                Err(_) => Value::Null,
                Ok(range) => {
                    valid += 1;
                    assert_eq!(range.raw(), input, "raw text must be preserved");
                    let set: Vec<Vec<&str>> = range
                        .comparators()
                        .map(|set| set.iter().map(|c| c.as_str()).collect())
                        .collect();
                    // The normalized text is the set, joined.
                    let joined = set
                        .iter()
                        .map(|set| set.join(" "))
                        .collect::<Vec<_>>()
                        .join("||");
                    assert_eq!(range.normalized(), joined, "{input:?}");
                    assert_eq!(range.to_string(), joined, "{input:?}");
                    serde_json::json!({
                        "valid": valid_range(input, *options),
                        "set": set,
                    })
                }
            };
            if &actual != expected {
                mismatches.push(format!(
                    "ranges:{index}:{input:?} => oam {actual} ({}), node-semver {expected}",
                    parsed.err().map(|e| e.to_string()).unwrap_or_default()
                ));
            }
            if parsed_is_err_but_valid_range_is_some(input, *options) {
                mismatches.push(format!("ranges:{index}:{input:?} => valid_range disagrees"));
            }
        }
    }
    assert!(valid >= 2000, "only {valid} valid parses in the table");
    assert_only_known("ranges", mismatches, rows.len() * options.len());
}

fn parsed_is_err_but_valid_range_is_some(input: &str, options: Options) -> bool {
    Range::parse_with(input, options).is_err() != valid_range(input, options).is_none()
}

#[test]
fn versions_satisfy_ranges_as_node_semver_says() {
    let fixture = fixture();
    let options = option_sets(&fixture);
    let version_texts = strings(&fixture["satisfyVersions"]);
    assert!(version_texts.len() >= 60);
    let rows = rows(&fixture, "ranges");
    let mut mismatches = Vec::new();
    let mut checked = 0;
    let mut satisfied = 0;
    for (index, options) in options.iter().enumerate() {
        // node-semver reads a version string with the range's own looseness;
        // one that does not parse satisfies nothing.
        let versions: Vec<Option<Version>> = version_texts
            .iter()
            .map(|v| Version::parse_with(v, options.loose).ok())
            .collect();
        for row in rows {
            let input = text(&row["input"]);
            let expected = &row["satisfies"][index];
            let Ok(range) = Range::parse_with(input, *options) else {
                // Whether it should have parsed is the desugaring test's job.
                continue;
            };
            let Some(expected) = expected.as_str() else {
                continue;
            };
            for (v, version) in versions.iter().enumerate() {
                let actual = version.as_ref().is_some_and(|v| range.satisfied_by(v));
                let wanted = expected.as_bytes()[v] == b'1';
                checked += 1;
                satisfied += usize::from(actual);
                if actual != wanted {
                    mismatches.push(format!(
                        "satisfies:{index}:{input:?}:{} => oam {actual}, node-semver {wanted}",
                        version_texts[v]
                    ));
                }
            }
        }
    }
    assert!(checked >= 200_000, "only {checked} pairs checked");
    assert!(satisfied >= 20_000, "only {satisfied} pairs satisfied");
    assert_only_known("satisfies", mismatches, checked);
}

#[test]
fn max_and_min_satisfying_pick_what_node_semver_picks() {
    let fixture = fixture();
    let options = option_sets(&fixture);
    let lists: Vec<Vec<&str>> = rows(&fixture, "satisfyingLists")
        .iter()
        .map(strings)
        .collect();
    let rows = rows(&fixture, "ranges");
    let mut mismatches = Vec::new();
    let mut checked = 0;
    let mut found = 0;
    for (index, options) in options.iter().enumerate() {
        // Unparseable entries are skipped; the answer is reported as the
        // text of the entry it came from.
        let parsed: Vec<Vec<(usize, Version)>> = lists
            .iter()
            .map(|list| {
                list.iter()
                    .enumerate()
                    .filter_map(|(i, v)| Some((i, Version::parse_with(v, options.loose).ok()?)))
                    .collect()
            })
            .collect();
        for row in rows {
            let input = text(&row["input"]);
            let range = Range::parse_with(input, *options).ok();
            for (l, list) in parsed.iter().enumerate() {
                let pick = |chosen: Option<&Version>| {
                    chosen
                        .and_then(|chosen| list.iter().find(|(_, v)| std::ptr::eq(v, chosen)))
                        .map(|(i, _)| lists[l][*i])
                };
                let versions = || list.iter().map(|(_, v)| v);
                let max = pick(range.as_ref().and_then(|r| r.max_satisfying(versions())));
                let min = pick(range.as_ref().and_then(|r| r.min_satisfying(versions())));
                checked += 2;
                found += usize::from(max.is_some());
                for (name, actual) in [("max", max), ("min", min)] {
                    let wanted = row[name][index][l].as_str();
                    if actual != wanted {
                        mismatches.push(format!(
                            "maxmin:{name}:{index}:{l}:{input:?} => oam {actual:?}, node-semver {wanted:?}"
                        ));
                    }
                }
            }
        }
    }
    assert!(
        found >= 5_000,
        "only {found} of {checked} lookups found a version"
    );
    assert_only_known("maxmin", mismatches, checked);
}

#[test]
fn ranges_relate_as_node_semver_relates_them() {
    let fixture = fixture();
    let table = &fixture["pairs"];
    let inputs = strings(&table["ranges"]);
    assert!(inputs.len() >= 80, "table shrank to {}", inputs.len());
    type Relation = fn(&Range, &Range) -> bool;
    let cases: [(&str, Relation, bool); 4] = [
        ("intersects", intersects, false),
        ("intersectsIncludePrerelease", intersects, true),
        ("subset", subset, false),
        ("subsetIncludePrerelease", subset, true),
    ];
    for (name, relation, include_prerelease) in cases {
        let options = Options {
            loose: false,
            include_prerelease,
        };
        let ranges: Vec<Option<Range>> = inputs
            .iter()
            .map(|input| Range::parse_with(input, options).ok())
            .collect();
        let expected = strings(&table[name]);
        let mut mismatches = Vec::new();
        let mut truths = 0;
        for (i, a) in ranges.iter().enumerate() {
            for (j, b) in ranges.iter().enumerate() {
                let actual = match (a, b) {
                    (Some(a), Some(b)) => {
                        if relation(a, b) {
                            '1'
                        } else {
                            '0'
                        }
                    }
                    // node-semver's subset() answers true for two identical
                    // strings before it parses either; with parsed ranges
                    // there is nothing to ask.
                    _ if name.starts_with("subset") && inputs[i] == inputs[j] => '1',
                    _ => 'E',
                };
                truths += usize::from(actual == '1');
                let wanted = expected[i].as_bytes()[j] as char;
                if actual != wanted {
                    mismatches.push(format!(
                        "{name}:{:?}|{:?} => oam {actual}, node-semver {wanted}",
                        inputs[i], inputs[j]
                    ));
                }
            }
        }
        assert!(truths >= 500, "{name}: only {truths} true answers");
        assert_only_known(name, mismatches, ranges.len() * ranges.len());
    }
}

#[test]
fn the_fixture_names_its_oracle() {
    // The tables are only evidence if they say what produced them.
    let fixture = fixture();
    let generator = &fixture["generator"];
    for key in ["node", "npm", "semver"] {
        assert!(
            generator[key].as_str().is_some_and(|v| !v.is_empty()),
            "generator.{key} missing"
        );
    }
}
