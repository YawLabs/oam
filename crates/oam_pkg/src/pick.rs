//! Choosing which published version of a package to install.
//!
//! A port of npm's `npm-pick-manifest`, which is what turns "the user asked
//! for `^1.2.0`" into one version out of a packument. The rules are not
//! obvious and npm's are the only definition of them, so this follows the
//! source stage by stage rather than a description of it:
//!
//! 1. **A tag is exact.** If the wanted spec is a dist-tag (`next`), the
//!    tag's version is the answer -- but only when that version is still
//!    within the `before` cutoff; otherwise the highest version at or below
//!    it wins.
//! 2. **An exact version is exact.** `1.2.3` (loosely read, so `v1.2.3` and
//!    `=1.2.3` count) either exists or the answer is "no match".
//! 3. **`latest` wins when it satisfies.** For a range, if the `latest`
//!    dist-tag's version satisfies the range and is not deprecated, has a
//!    working `engines` check, and is not excluded by the cutoff, it is
//!    taken -- npm prefers the tag over the numerically highest version.
//! 4. **Otherwise, sort.** Every version in the packument that satisfies the
//!    range is ordered by, in turn: not avoided, not restricted, not staged,
//!    not deprecated *and* engine-ok, engine-ok, not deprecated, then semver
//!    precedence descending. The first wins.
//!
//! Deprecation and the engine check are tie-breaks rather than filters: a
//! deprecated version is still installable, it just loses to a
//! non-deprecated one. That is why `oam add` on a package whose only release
//! is deprecated still works.
//!
//! # What is not here
//!
//! `avoid`, `avoidStrict`, staged versions, and policy restrictions: the
//! first is npm's `--prefer-dedupe`/audit machinery, and the last three are
//! registry features oam does not read yet. Their terms are dropped from the
//! sort rather than approximated -- a version that would have been avoided
//! simply sorts normally, which is what npm does when `avoid` is unset.
//!
//! The returned manifest is the packument's own version object, unmodified:
//! npm runs `npm-normalize-package-bin` over it on the way out; oam does not
//! normalize `bin` at all. `entry.rs` copies the field verbatim, and
//! `oam_loader`'s `link_bins` accepts both the string and the object forms.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::semver::{Options, Range, Version};

/// Why no version could be picked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PickError {
    /// The packument is not a JSON object, or has no `versions` map.
    #[error("the registry response for {name:?} is not a package document (no `versions` object)")]
    NotAPackument {
        /// The package name the request was for.
        name: String,
    },
    /// A dist-tag that the packument does not carry.
    #[error("{name}@{wanted}: the registry has no dist-tag {wanted:?}")]
    UnknownTag {
        /// The package name.
        name: String,
        /// The tag asked for.
        wanted: String,
    },
    /// The tag's version is missing from `versions` (a broken packument).
    #[error(
        "{name}@{wanted}: dist-tag {wanted:?} points at {version}, which the packument does not carry"
    )]
    TagVersionMissing {
        /// The package name.
        name: String,
        /// The tag asked for.
        wanted: String,
        /// The version the tag names.
        version: String,
    },
    /// A version or range that nothing in the packument satisfies.
    #[error("no matching version found for {name}@{wanted}")]
    NoMatch {
        /// The package name.
        name: String,
        /// The spec the user asked for, as written.
        wanted: String,
    },
    /// The packument has no versions at all.
    #[error("no versions available for {name}")]
    NoVersions {
        /// The package name.
        name: String,
    },
}

/// The npm dist-tag a range falls back to when it has nothing better.
pub const DEFAULT_TAG: &str = "latest";

/// What a [`pick`] found, and why.
#[derive(Debug, Clone)]
pub struct Picked {
    /// The version chosen, as the packument spells it.
    pub version: String,
    /// The packument's object for that version.
    pub manifest: Value,
    /// Whether npm's `latest`-tag shortcut chose it (rather than the sort).
    pub from_default_tag: bool,
}

/// The environment an `engines` check is made against.
#[derive(Debug, Clone)]
pub struct EngineEnv {
    /// The node version oam claims (`process.version`, e.g. `v26.13.1`).
    pub node: Option<Version>,
    /// The npm version, when something is pretending to be npm. `oam add`
    /// leaves this unset: oam is not npm and does not claim its version.
    pub npm: Option<Version>,
}

impl EngineEnv {
    /// An environment with no engine checks at all (`checkEngine` with a
    /// falsy `nodeVer` returns immediately).
    pub fn none() -> EngineEnv {
        EngineEnv {
            node: None,
            npm: None,
        }
    }

    /// The node version oam claims, from `OAM_NODE_VERSION`-style text.
    ///
    /// Text that does not parse is treated as "no check" rather than as a
    /// failure: an unparsable version would otherwise make every package
    /// with an `engines` field unpickable, which is a much worse outcome
    /// than skipping a check npm only uses as a tie-break.
    pub fn node(text: &str) -> EngineEnv {
        EngineEnv {
            node: Version::parse(text).ok(),
            npm: None,
        }
    }

    /// Whether `manifest`'s `engines` field accepts this environment, as
    /// `npm-install-checks`'s `checkEngine` decides it: absent `engines`, or
    /// an `engines.node`/`engines.npm` that the environment satisfies. A
    /// range that does not parse counts as a failure, which is what npm's
    /// `semver.satisfies` throwing amounts to (`engineOk` catches it as "not
    /// ok").
    ///
    /// `includePrerelease: true` and NOT loose is npm's choice here, and both
    /// halves matter: the first lets `>=18` accept `18.0.0-rc.1`, and the
    /// second keeps this as strict as npm -- a loose parse would accept
    /// `engines` spellings npm rejects (`>=018`), which would install a
    /// version npm refuses.
    pub fn accepts(&self, manifest: &Value) -> bool {
        let Some(engines) = manifest.get("engines").and_then(Value::as_object) else {
            return true;
        };
        let check = |want: Option<&str>, have: Option<&Version>| -> bool {
            let Some(want) = want else { return true };
            let Some(have) = have else { return true };
            let options = Options {
                loose: false,
                include_prerelease: true,
            };
            match Range::parse_with(want, options) {
                Ok(range) => range.satisfied_by(have),
                Err(_) => false,
            }
        };
        let node_want = engines.get("node").and_then(Value::as_str);
        let npm_want = engines.get("npm").and_then(Value::as_str);
        check(node_want, self.node.as_ref()) && check(npm_want, self.npm.as_ref())
    }
}

/// One version of a packument, parsed once.
struct Candidate {
    text: String,
    version: Version,
    manifest: Value,
}

impl Candidate {
    /// Whether the version is marked deprecated (npm's `mani.deprecated`).
    ///
    /// npm tests it as a bare truthiness check in the sort (`!mania.deprecated`),
    /// so `"deprecated": ""` or `false` does NOT mark a version deprecated --
    /// only a non-empty value does. An empty-string deprecation message is a
    /// real shape (a registry that unpublishes a deprecation notice), and
    /// treating it as deprecated would silently prefer an older release.
    fn deprecated(&self) -> bool {
        match self.manifest.get("deprecated") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Array(_) | Value::Object(_)) => true,
        }
    }
}

/// The `versions` map of a packument, in the order it holds them.
fn candidates(name: &str, packument: &Value) -> Result<Vec<Candidate>, PickError> {
    let versions = packument
        .get("versions")
        .and_then(Value::as_object)
        .ok_or_else(|| PickError::NotAPackument {
            name: name.to_owned(),
        })?;
    let mut out = Vec::with_capacity(versions.len());
    for (text, manifest) in versions {
        // A version the packument lists but that is not parseable as semver
        // cannot be compared; npm would throw on it inside `semver.rcompare`
        // during the sort. Skipping it is the same outcome (it never wins),
        // without taking down the whole pick.
        let Ok(version) = Version::parse_loose(text) else {
            continue;
        };
        out.push(Candidate {
            text: text.clone(),
            version,
            manifest: manifest.clone(),
        });
    }
    Ok(out)
}

/// A packument's `dist-tags`, keys kept exactly as the registry sent them:
/// npm looks a dist-tag up by its exact key.
fn dist_tags(packument: &Value) -> BTreeMap<String, String> {
    packument
        .get("dist-tags")
        .and_then(Value::as_object)
        .map(|tags| {
            tags.iter()
                .filter_map(|(tag, version)| Some((tag.clone(), version.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

/// Picks the version of `packument` that `wanted` names, as npm does.
///
/// `wanted` is the spec text after the package name: `1.2.3`, `^1.2.0`,
/// `next`, or empty (meaning the `latest` tag). `name` is used for messages
/// only, but a caller should pass the packument's own `name` so a diagnostic
/// reads like npm's.
///
/// `before` is npm's `--before` cutoff as an ISO-8601 timestamp: a version
/// published after it is not eligible. `None` means no cutoff.
///
/// # Errors
///
/// [`PickError::NoMatch`] when nothing satisfies the request,
/// [`PickError::UnknownTag`] for a tag the packument does not carry, and
/// [`PickError::NotAPackument`] when the response has no `versions`.
pub fn pick(
    name: &str,
    packument: &Value,
    wanted: &str,
    before: Option<&str>,
    env: &EngineEnv,
) -> Result<Picked, PickError> {
    let all = candidates(name, packument)?;
    if all.is_empty() {
        return Err(PickError::NoVersions {
            name: name.to_owned(),
        });
    }
    let tags = dist_tags(packument);
    let wanted = wanted.trim();

    // npm classifies the spec with npm-package-arg and accepts only a tag, a
    // version or a range. Our `spec` module already did that classification
    // before calling; re-deriving it here from the text keeps this function
    // usable on its own, and matches npm's `npa.resolve(name, wanted || 'latest')`.
    let text = if wanted.is_empty() {
        DEFAULT_TAG
    } else {
        wanted
    };

    // A tag that is not the implicit default must be that exact tag.
    if !wanted.is_empty() && is_tag(text) && tags.contains_key(text) {
        let version = &tags[text];
        let Some(candidate) = all.iter().find(|c| c.text == *version) else {
            return Err(PickError::TagVersionMissing {
                name: name.to_owned(),
                wanted: text.to_owned(),
                version: version.clone(),
            });
        };
        // `isBefore`: the tagged version is used only when it is not past the
        // cutoff; otherwise npm falls back to the highest version <= it.
        if within_before(packument, &candidate.text, before) {
            return Ok(Picked {
                version: candidate.text.clone(),
                manifest: candidate.manifest.clone(),
                from_default_tag: false,
            });
        }
        let bound = format!("<={}", candidate.version.normalized());
        return pick(name, packument, &bound, before, env);
    }

    // A bare tag the packument does not carry. npm's `distTags[wanted]` is
    // then undefined, `pickManifest` returns no manifest, and the public
    // wrapper throws `No matching version found for <name>@<wanted>` with
    // code ETARGET. Same outcome here, with the tag named.
    if !wanted.is_empty() && is_tag(text) {
        return Err(PickError::UnknownTag {
            name: name.to_owned(),
            wanted: text.to_owned(),
        });
    }

    // An exact version must exist exactly. npm asks `semver.valid(wanted,
    // { loose: true })`: a truthy answer means npa classified the spec as a
    // version (not a range), and `semver.clean` then gives the canonical text
    // to look up in `versions`. Our `parse_loose` IS that test -- it is
    // anchored, so it succeeds only when the whole text is a version, which
    // the oracle in `tests/fixtures/semver.json` confirms: `1` and `1.2`
    // error (they are ranges), while `=1.2.3`, `v1.2.3` and `1.2.3+b` parse.
    //
    // The lookup is on `normalized()`, the text WITHOUT build metadata,
    // because that is what `clean('1.2.3+b')` returns -- comparing the parsed
    // values directly would treat `1.2.3+b` and the `1.2.3` entry as
    // different and miss the version npm finds.
    if let Ok(exact) = Version::parse_loose(text) {
        let cleaned = exact.normalized();
        let found = all
            .iter()
            .find(|c| c.version.normalized() == cleaned)
            .filter(|c| within_before(packument, &c.text, before));
        return match found {
            Some(candidate) => Ok(Picked {
                version: candidate.text.clone(),
                manifest: candidate.manifest.clone(),
                from_default_tag: false,
            }),
            None => Err(PickError::NoMatch {
                name: name.to_owned(),
                wanted: text.to_owned(),
            }),
        };
    }

    // A named tag returned above (its version, or `UnknownTag`), so for a
    // non-empty spec `text` is a version or range. An empty spec is the
    // implicit `latest`, which the shortcut below reads off `dist-tags`, so
    // its range is `*`.
    let range_text = if wanted.is_empty() {
        "*"
    } else {
        debug_assert!(!is_tag(text), "every tag case returned above");
        text
    };
    let options = Options::LOOSE;
    let range = Range::parse_with(range_text, options).map_err(|_| PickError::NoMatch {
        name: name.to_owned(),
        wanted: text.to_owned(),
    })?;

    // The `latest` shortcut: the tag beats the numerically highest version
    // when it satisfies the range and is otherwise acceptable.
    if let Some(default_ver) = tags.get(DEFAULT_TAG)
        && let Some(candidate) = all.iter().find(|c| c.text == *default_ver)
        && range.satisfied_by(&candidate.version)
        && !candidate.deprecated()
        && env.accepts(&candidate.manifest)
        && within_before(packument, &candidate.text, before)
    {
        return Ok(Picked {
            version: candidate.text.clone(),
            manifest: candidate.manifest.clone(),
            from_default_tag: true,
        });
    }

    let mut matching: Vec<&Candidate> = all
        .iter()
        .filter(|c| within_before(packument, &c.text, before))
        .filter(|c| range.satisfied_by(&c.version))
        .collect();
    if matching.is_empty() {
        return Err(PickError::NoMatch {
            name: name.to_owned(),
            wanted: text.to_owned(),
        });
    }

    // npm's sort comparator, term by term. Its three preference terms are
    // `(notDeprecated && engineOk)`, then `engineOk`, then `notDeprecated`,
    // each compared descending, and `rank` below is exactly their
    // lexicographic order encoded as 0..=3 (the two are equivalent because
    // the rank is monotonic in that tuple: TT < FT < TF < FF). Then semver
    // precedence descending.
    matching.sort_by(|a, b| {
        let engine_a = env.accepts(&a.manifest);
        let engine_b = env.accepts(&b.manifest);
        let depr_a = a.deprecated();
        let depr_b = b.deprecated();
        let rank = |not_deprecated: bool, engine: bool| -> u8 {
            match (not_deprecated, engine) {
                (true, true) => 0,
                (false, true) => 1,
                (true, false) => 2,
                (false, false) => 3,
            }
        };
        rank(!depr_a, engine_a)
            .cmp(&rank(!depr_b, engine_b))
            // Precedence descending: the higher version wins.
            .then_with(|| b.version.compare(&a.version))
            // Build metadata does not affect precedence, but a stable tie
            // break keeps the result deterministic across map orders.
            .then_with(|| b.version.compare_build(&a.version))
            .then_with(|| a.text.cmp(&b.text))
    });

    let winner = matching[0];
    Ok(Picked {
        version: winner.text.clone(),
        manifest: winner.manifest.clone(),
        from_default_tag: false,
    })
}

/// Whether `text` is a dist-tag rather than a version or a range: npm's
/// `npa.resolve` calls it a tag when it is neither.
fn is_tag(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    if Version::parse_loose(text).is_ok() {
        return false;
    }
    // A range is anything node-semver can parse as one, `*` included. A tag
    // is the leftover: an identifier like `next`, `beta`, `latest`.
    Range::parse_with(text, Options::LOOSE).is_err()
}

/// Whether a version is still eligible under npm's `--before` cutoff.
///
/// npm's `isBefore(verTimes, ver, time)`: true when there is no cutoff, when
/// the packument records no publish time for the version, or when that time
/// is at or before the cutoff. A packument with no `time` map therefore makes
/// every version eligible, which is what a minimal registry serves.
fn within_before(packument: &Value, version: &str, before: Option<&str>) -> bool {
    let Some(before) = before else {
        return true;
    };
    let Some(published) = packument
        .get("time")
        .and_then(Value::as_object)
        .and_then(|time| time.get(version))
        .and_then(Value::as_str)
    else {
        return true;
    };
    match (parse_iso_seconds(published), parse_iso_seconds(before)) {
        // Unparseable times are treated as eligible: a cutoff oam cannot
        // evaluate must not silently hide every version.
        (Some(published), Some(cutoff)) => published <= cutoff,
        _ => true,
    }
}

/// Seconds since the Unix epoch for an ISO-8601 timestamp, or `None` when it
/// is not one. Handles the `YYYY-MM-DDTHH:MM:SS(.fff)?(Z|+HH:MM|-HH:MM)` shape
/// a registry serves (also a bare `+HH`/`-HH`); a date alone is midnight UTC.
/// An impossible calendar date (`2020-02-31`) or an out-of-range offset is
/// rejected rather than rolled over.
fn parse_iso_seconds(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, rest) = match text.split_once(['T', 't', ' ']) {
        Some((date, rest)) => (date, Some(rest)),
        None => (text, None),
    };
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if !(1..=12).contains(&month) {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=month_days).contains(&day) {
        return None;
    }
    let (hour, minute, second, offset) = match rest {
        None => (0, 0, 0, 0),
        Some(rest) => {
            let rest = rest.trim();
            // Split off the zone designator: `Z`/`z` is UTC, `+HH:MM`/`-HH:MM`
            // (or bare `+HH`/`-HH`) is a numeric offset from UTC. Local time
            // in offset +HH:MM means UTC = local - offset.
            let (time, offset) = if let Some(stripped) = rest.strip_suffix(['Z', 'z']) {
                (stripped, 0)
            } else if let Some(at) = rest.rfind(['+', '-']) {
                let (time, zone) = rest.split_at(at);
                (time, parse_zone(zone)?)
            } else {
                // No zone designator: read as UTC, as before.
                (rest, 0)
            };
            let mut time = time.split(':');
            let hour: i64 = time.next()?.parse().ok()?;
            let minute: i64 = time.next().unwrap_or("0").parse().ok()?;
            let second: i64 = time
                .next()
                .unwrap_or("0")
                .split('.')
                .next()
                .unwrap_or("0")
                .parse()
                .ok()?;
            (hour, minute, second, offset)
        }
    };
    // Days from civil date (Howard Hinnant's algorithm), valid for the
    // proleptic Gregorian calendar.
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hour * 3600 + minute * 60 + second - offset)
}

/// Seconds a `+HH:MM`/`-HH:MM` zone suffix is ahead of UTC, or `None` when it
/// is malformed or out of range (hours at most 23, minutes at most 59).
fn parse_zone(zone: &str) -> Option<i64> {
    let sign = match *zone.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let body = &zone[1..];
    let (hh, mm) = match body.split_once(':') {
        Some((hh, mm)) => (hh, mm),
        None => (body, "0"),
    };
    if hh.is_empty() || hh.len() > 2 || mm.len() > 2 {
        return None;
    }
    let hours: i64 = hh.parse().ok()?;
    let minutes: i64 = mm.parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3600 + minutes * 60))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, json};

    fn packument(versions: &[(&str, Value)], tags: &[(&str, &str)]) -> Value {
        let mut map = Map::new();
        for (version, manifest) in versions {
            map.insert(version.to_string(), manifest.clone());
        }
        let mut dist = Map::new();
        for (tag, version) in tags {
            dist.insert(tag.to_string(), json!(version));
        }
        json!({
            "name": "demo",
            "dist-tags": Value::Object(dist),
            "versions": Value::Object(map),
        })
    }

    fn manifest(version: &str) -> Value {
        json!({ "name": "demo", "version": version })
    }

    /// The `latest` tag beats the numerically highest version, which is the
    /// rule that surprises people: `1.9.0` published as `latest` wins over a
    /// higher `2.0.0` that is not tagged.
    #[test]
    fn the_latest_tag_wins_over_a_higher_version_when_it_satisfies() {
        let doc = packument(
            &[("1.9.0", manifest("1.9.0")), ("2.0.0", manifest("2.0.0"))],
            &[("latest", "1.9.0")],
        );
        let picked = pick("demo", &doc, "^1.0.0", None, &EngineEnv::none()).unwrap();
        assert_eq!(picked.version, "1.9.0");
        assert!(picked.from_default_tag);
    }

    /// When `latest` does not satisfy the range, the highest satisfying
    /// version wins.
    #[test]
    fn a_range_latest_does_not_satisfy_falls_back_to_the_highest() {
        let doc = packument(
            &[
                ("1.0.0", manifest("1.0.0")),
                ("1.2.0", manifest("1.2.0")),
                ("2.0.0", manifest("2.0.0")),
            ],
            &[("latest", "2.0.0")],
        );
        let picked = pick("demo", &doc, "^1.0.0", None, &EngineEnv::none()).unwrap();
        assert_eq!(picked.version, "1.2.0");
        assert!(!picked.from_default_tag);
    }

    /// A partial version is a RANGE, not a version: `1.2` means "the highest
    /// 1.2.x", which is npm's `semver.valid('1.2') === null`. A build-
    /// metadata suffix is still a version, because `semver.clean('1.2.3+b')`
    /// is `1.2.3`.
    #[test]
    fn a_partial_version_is_a_range_and_build_metadata_is_not() {
        let doc = packument(
            &[
                ("1.2.0", manifest("1.2.0")),
                ("1.2.5", manifest("1.2.5")),
                ("1.3.0", manifest("1.3.0")),
            ],
            &[("latest", "1.3.0")],
        );
        // `1.2` is a range: the highest 1.2.x.
        let picked = pick("demo", &doc, "1.2", None, &EngineEnv::none()).unwrap();
        assert_eq!(
            picked.version, "1.2.5",
            "`1.2` is a range, not an exact version"
        );

        // `1.2.3+b` is a version, and its build metadata does not stop the
        // lookup finding the `1.2.3` entry.
        let doc = packument(
            &[("1.2.3", manifest("1.2.3")), ("1.2.4", manifest("1.2.4"))],
            &[("latest", "1.2.4")],
        );
        let picked = pick("demo", &doc, "1.2.3+b", None, &EngineEnv::none()).unwrap();
        assert_eq!(picked.version, "1.2.3", "clean() drops build metadata");
    }

    /// An empty spec means the `latest` tag.
    #[test]
    fn an_empty_spec_is_the_latest_tag() {
        let doc = packument(
            &[("1.0.0", manifest("1.0.0")), ("2.0.0", manifest("2.0.0"))],
            &[("latest", "1.0.0")],
        );
        let picked = pick("demo", &doc, "", None, &EngineEnv::none()).unwrap();
        assert_eq!(picked.version, "1.0.0");
        assert!(picked.from_default_tag);
    }

    /// A named tag is exact: `next` means what `next` points at, even when a
    /// higher version exists.
    #[test]
    fn a_named_tag_is_exact() {
        let doc = packument(
            &[
                ("1.0.0", manifest("1.0.0")),
                ("2.0.0-beta.1", manifest("2.0.0-beta.1")),
            ],
            &[("latest", "1.0.0"), ("next", "2.0.0-beta.1")],
        );
        let picked = pick("demo", &doc, "next", None, &EngineEnv::none()).unwrap();
        assert_eq!(picked.version, "2.0.0-beta.1");
    }

    /// A tag the packument does not carry is an error naming the tag.
    #[test]
    fn an_unknown_tag_is_refused_by_name() {
        let doc = packument(&[("1.0.0", manifest("1.0.0"))], &[("latest", "1.0.0")]);
        let err = pick("demo", &doc, "canary", None, &EngineEnv::none()).unwrap_err();
        match err {
            PickError::UnknownTag { wanted, .. } => assert_eq!(wanted, "canary"),
            other => panic!("expected UnknownTag, got {other:?}"),
        }
    }

    /// An exact version is exact: it is not rounded to a satisfying range.
    #[test]
    fn an_exact_version_must_exist() {
        let doc = packument(
            &[("1.0.0", manifest("1.0.0")), ("1.0.1", manifest("1.0.1"))],
            &[("latest", "1.0.1")],
        );
        let picked = pick("demo", &doc, "1.0.0", None, &EngineEnv::none()).unwrap();
        assert_eq!(picked.version, "1.0.0");
        let err = pick("demo", &doc, "1.0.2", None, &EngineEnv::none()).unwrap_err();
        assert!(matches!(err, PickError::NoMatch { .. }), "{err:?}");
    }

    /// A deprecated version still installs, but loses to a live one.
    #[test]
    fn a_deprecated_version_loses_to_a_live_one() {
        let mut deprecated = manifest("2.0.0");
        deprecated["deprecated"] = json!("use something else");
        let doc = packument(
            &[("1.0.0", manifest("1.0.0")), ("2.0.0", deprecated)],
            &[("latest", "1.0.0")],
        );
        // `latest` is 1.0.0 and satisfies, so it wins outright.
        let picked = pick("demo", &doc, "^1.0.0", None, &EngineEnv::none()).unwrap();
        assert_eq!(picked.version, "1.0.0");

        // With no satisfying latest, the live version beats the higher
        // deprecated one -- deprecation is a tie-break, not a filter.
        let doc = packument(
            &[
                ("1.0.0", manifest("1.0.0")),
                ("2.0.0", {
                    let mut d = manifest("2.0.0");
                    d["deprecated"] = json!("old");
                    d
                }),
            ],
            &[("latest", "3.0.0")],
        );
        let picked = pick("demo", &doc, "*", None, &EngineEnv::none()).unwrap();
        assert_eq!(picked.version, "1.0.0", "the live version wins the sort");
    }

    /// A version whose `engines.node` excludes oam's claimed node loses to
    /// one that accepts it, even when it is higher.
    #[test]
    fn an_unsupported_engine_loses_the_sort() {
        let mut old = manifest("1.0.0");
        old["engines"] = json!({ "node": ">=99" });
        let doc = packument(
            &[("1.0.0", old), ("2.0.0", manifest("2.0.0"))],
            &[("latest", "2.0.0")],
        );
        let env = EngineEnv::node("v26.13.1");
        let picked = pick("demo", &doc, "*", None, &env).unwrap();
        assert_eq!(picked.version, "2.0.0");

        // And with only the bad one available, it still installs: the engine
        // check is a preference in the sort, not a refusal.
        let doc = packument(
            &[("1.0.0", {
                let mut d = manifest("1.0.0");
                d["engines"] = json!({ "node": ">=99" });
                d
            })],
            &[("latest", "1.0.0")],
        );
        let picked = pick("demo", &doc, "*", None, &env).unwrap();
        assert_eq!(picked.version, "1.0.0");
    }

    /// The `latest` shortcut requires the engine check to pass, so a bad
    /// `latest` does not short-circuit the sort.
    #[test]
    fn a_latest_with_a_bad_engine_does_not_short_circuit() {
        let mut bad = manifest("2.0.0");
        bad["engines"] = json!({ "node": ">=99" });
        let doc = packument(
            &[("1.0.0", manifest("1.0.0")), ("2.0.0", bad)],
            &[("latest", "2.0.0")],
        );
        let env = EngineEnv::node("v26.13.1");
        let picked = pick("demo", &doc, "^1.0.0 || ^2.0.0", None, &env).unwrap();
        assert_eq!(picked.version, "1.0.0");
        assert!(!picked.from_default_tag);
    }

    /// A `before` cutoff hides a version published after it, and a version
    /// with no recorded publish time stays eligible.
    #[test]
    fn a_before_cutoff_hides_later_versions() {
        let doc = json!({
            "name": "demo",
            "dist-tags": { "latest": "2.0.0" },
            "time": {
                "1.0.0": "2020-01-01T00:00:00.000Z",
                "2.0.0": "2021-06-01T12:00:00.000Z"
            },
            "versions": {
                "1.0.0": { "name": "demo", "version": "1.0.0" },
                "2.0.0": { "name": "demo", "version": "2.0.0" }
            }
        });
        let picked = pick(
            "demo",
            &doc,
            "*",
            Some("2020-06-01T00:00:00Z"),
            &EngineEnv::none(),
        )
        .unwrap();
        assert_eq!(picked.version, "1.0.0", "2.0.0 is after the cutoff");

        // No cutoff at all: the newest wins.
        let picked = pick("demo", &doc, "*", None, &EngineEnv::none()).unwrap();
        assert_eq!(picked.version, "2.0.0");
    }

    /// A packument with no `versions` is not a packument, and says so.
    #[test]
    fn a_response_without_versions_is_refused() {
        let err = pick(
            "demo",
            &json!({"name": "demo"}),
            "*",
            None,
            &EngineEnv::none(),
        )
        .unwrap_err();
        assert!(matches!(err, PickError::NotAPackument { .. }), "{err:?}");
    }

    /// The ISO parser agrees with known timestamps, including a date alone.
    #[test]
    fn iso_parsing_matches_known_timestamps() {
        assert_eq!(parse_iso_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso_seconds("1970-01-02"), Some(86400));
        assert_eq!(
            parse_iso_seconds("2020-01-01T00:00:00.000Z"),
            Some(1_577_836_800)
        );
        assert_eq!(parse_iso_seconds("not a time"), None);
        // Ordering is what the cutoff uses.
        assert!(
            parse_iso_seconds("2020-06-01T00:00:00Z") < parse_iso_seconds("2021-06-01T12:00:00Z")
        );
    }

    /// Numeric timezone offsets are honoured (UTC = local - offset) and
    /// impossible calendar dates are rejected rather than rolled over.
    #[test]
    fn iso_parsing_handles_offsets_and_rejects_impossible_dates() {
        assert_eq!(parse_iso_seconds("1970-01-01T02:00:00+02:00"), Some(0));
        // -05:00 is behind UTC, so its local evening is later in UTC.
        assert_eq!(
            parse_iso_seconds("1969-12-31T19:00:00-05:00"),
            Some(0),
            "-05:00 shifts forward"
        );
        assert_eq!(
            parse_iso_seconds("2020-01-01T00:00:00Z"),
            Some(1_577_836_800)
        );
        assert_eq!(parse_iso_seconds("2020-02-31"), None);
        assert_eq!(parse_iso_seconds("2021-02-29"), None);
        assert!(parse_iso_seconds("2020-02-29").is_some(), "leap year");
        assert_eq!(parse_iso_seconds("2020-01-01T00:00:00-24:00"), None);
        assert_eq!(parse_iso_seconds("2020-01-01T00:00:00+02:60"), None);
        // A bare-hour offset (`+HH`/`-HH`) means zero minutes, so it shifts
        // exactly like the `:00` form.
        assert_eq!(parse_iso_seconds("1970-01-01T02:00:00+02"), Some(0));
        assert_eq!(parse_iso_seconds("1969-12-31T19:00:00-05"), Some(0));
        // A malformed zone is rejected: nothing after the sign, or more than
        // two hour digits.
        assert_eq!(parse_iso_seconds("2020-01-01T00:00:00+"), None);
        assert_eq!(parse_iso_seconds("2020-01-01T00:00:00+123:00"), None);
        // A one-digit minute field is accepted and read as that many minutes:
        // 2020-01-01T00:00:00Z is 1577836800, and +02:05 is 7500 s ahead.
        assert_eq!(
            parse_iso_seconds("2020-01-01T00:00:00+02:5"),
            Some(1_577_836_800 - 7_500)
        );
        assert_eq!(parse_zone("+123:00"), None);
        assert_eq!(parse_zone("+"), None);
        // A date alone is still midnight UTC.
        assert_eq!(parse_iso_seconds("1970-01-01"), Some(0));
    }

    /// A prerelease version is not chosen for a plain range unless the range
    /// names a prerelease, which is node-semver's rule, not a special case
    /// added here.
    #[test]
    fn a_prerelease_does_not_win_a_plain_range() {
        let doc = packument(
            &[
                ("1.0.0", manifest("1.0.0")),
                ("2.0.0-beta.1", manifest("2.0.0-beta.1")),
            ],
            &[("latest", "1.0.0")],
        );
        let picked = pick("demo", &doc, "^1.0.0", None, &EngineEnv::none()).unwrap();
        assert_eq!(picked.version, "1.0.0");
        // But an explicit prerelease range finds it.
        let picked = pick("demo", &doc, ">=2.0.0-beta.0", None, &EngineEnv::none()).unwrap();
        assert_eq!(picked.version, "2.0.0-beta.1");
    }
}
