//! npm-flavoured semantic versioning: an owned implementation of
//! node-semver's behaviour.
//!
//! Why not the `semver` crate: it implements Cargo's grammar, which differs
//! from npm's exactly where it matters to a package manager -- `1.2.3`
//! means "exactly" here and "caret" there, there are no hyphen ranges or
//! `||`, partial versions and prerelease matching follow other rules. A
//! resolver that disagrees with npm about which versions satisfy a range
//! writes lockfiles npm would not.
//!
//! What "npm's grammar" means is whatever node-semver does: it is defined by
//! an implementation, a pipeline of regular-expression rewrites, not by a
//! specification. This module therefore ports that pipeline stage by stage
//! (see `range.rs`) over a small matcher that runs the same patterns the
//! same way (`re.rs`, `patterns.rs`), and is held to it by a differential
//! test against tables generated with the real library
//! (`tests/fixtures/`).
//!
//! The surface is what a resolver needs: [`Version`] (strict and loose
//! parsing, precedence), [`Range`] (parsing, [`satisfies`],
//! [`max_satisfying`] / [`min_satisfying`]), and the two range relations
//! peer dependencies are checked with, [`intersects`] and [`subset`].
//! Version arithmetic (`inc`, `diff`), `coerce`, `simplifyRange`,
//! `minVersion` and the `outside` family are not here.
//!
//! Derived from node-semver (ISC licence, copyright Isaac Z. Schlueter and
//! contributors).

mod algebra;
pub(crate) mod js;
mod patterns;
mod range;
mod re;
mod trim;
mod version;

pub use range::{Comparator, Op, Options, Range, RangeError};
pub use version::{Component, Identifier, MAX_LENGTH, MAX_SAFE_INTEGER, Version, VersionError};

/// Whether `version` satisfies `range`. See [`Range::satisfied_by`] for the
/// prerelease rule.
pub fn satisfies(version: &Version, range: &Range) -> bool {
    range.satisfied_by(version)
}

/// The highest of `versions` that satisfies `range`, if any.
pub fn max_satisfying<'a>(
    versions: impl IntoIterator<Item = &'a Version>,
    range: &Range,
) -> Option<&'a Version> {
    range.max_satisfying(versions)
}

/// The lowest of `versions` that satisfies `range`, if any.
pub fn min_satisfying<'a>(
    versions: impl IntoIterator<Item = &'a Version>,
    range: &Range,
) -> Option<&'a Version> {
    range.min_satisfying(versions)
}

/// The normalized form of `range` if it is one, as node-semver's
/// `validRange`: `*` for a range that matches everything, `None` for text
/// that is not a range.
pub fn valid_range(range: &str, options: Options) -> Option<String> {
    let normalized = Range::parse_with(range, options).ok()?.normalized();
    Some(if normalized.is_empty() {
        "*".to_owned()
    } else {
        normalized
    })
}

/// The normalized form of `version` if it is one, as node-semver's `valid`:
/// no build metadata, no prefix.
pub fn valid(version: &str, loose: bool) -> Option<String> {
    Version::parse_with(version, loose)
        .ok()
        .map(|version| version.normalized())
}

/// Whether some version could satisfy both ranges, as node-semver's
/// `intersects`.
///
/// The answer comes from comparing comparator bounds, not from enumerating
/// versions, and follows the prerelease mode of `a`; parse both ranges with
/// the same [`Options`]. A mismatched pair is a caller bug: the assertion
/// catches it in debug builds, and in release it gives an asymmetric answer
/// (the prerelease mode of `a` alone decides).
pub fn intersects(a: &Range, b: &Range) -> bool {
    debug_assert_eq!(
        a.options(),
        b.options(),
        "intersects needs both ranges parsed with the same Options"
    );
    algebra::intersects(a, b, a.options().include_prerelease)
}

/// Whether every version that satisfies `sub` also satisfies `dom`, as
/// node-semver's `subset`. A range that nothing satisfies is a subset of
/// every range.
///
/// Follows the prerelease mode of `sub`; parse both ranges with the same
/// [`Options`]. Without prereleases included, `>=1.2.3-rc` is not a subset
/// of `>=1.0.0`: the first admits prereleases of 1.2.3 and the second does
/// not. A mismatched pair is a caller bug: the assertion catches it in debug
/// builds, and in release it gives an asymmetric answer (the prerelease mode
/// of `sub` alone decides).
pub fn subset(sub: &Range, dom: &Range) -> bool {
    debug_assert_eq!(
        sub.options(),
        dom.options(),
        "subset needs both ranges parsed with the same Options"
    );
    algebra::subset(sub, dom, sub.options().include_prerelease)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_range_spells_any_as_a_star() {
        assert_eq!(valid_range("", Options::STRICT).as_deref(), Some("*"));
        assert_eq!(valid_range("x", Options::STRICT).as_deref(), Some("*"));
        assert_eq!(
            valid_range("~1.2.3", Options::STRICT).as_deref(),
            Some(">=1.2.3 <1.3.0-0")
        );
        assert_eq!(valid_range("blerg", Options::STRICT), None);
    }

    #[test]
    fn relations_between_ranges() {
        let r = |s: &str| Range::parse(s).expect("valid");
        assert!(intersects(&r("^1.2.0"), &r(">=1.5.0")));
        assert!(!intersects(&r("^1.2.0"), &r(">=2.0.0")));
        assert!(subset(&r("^1.2.3"), &r("1.x")));
        assert!(!subset(&r("1.x"), &r("^1.2.3")));
        assert!(subset(&r(">2 <1"), &r("1.0.0")));
        assert!(!subset(&r(">=1.2.3-rc"), &r(">=1.0.0")));
    }
}
