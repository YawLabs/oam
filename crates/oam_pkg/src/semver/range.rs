//! Ranges: parsing (node-semver's rewrite pipeline) and matching.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;

use super::js::{js_collapse_whitespace, js_increment, js_split_whitespace, js_trim};
use super::patterns::patterns;
use super::trim::trim_comparator_whitespace;
use super::version::{Version, VersionError};

/// How a version or range is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Options {
    /// Accept the sloppier spellings found in the npm registry (leading
    /// zeros, `=`/`v` prefixes, `1.2.3beta`), and drop the parts of a range
    /// that are not comparators instead of rejecting the whole range.
    pub loose: bool,
    /// Let prerelease versions satisfy a range like any other version,
    /// instead of only where a comparator names a prerelease of the same
    /// `major.minor.patch`. This changes how ranges desugar (lower bounds
    /// gain `-0`), so it is fixed when the range is parsed.
    pub include_prerelease: bool,
}

impl Options {
    /// Strict parsing, default prerelease rule.
    pub const STRICT: Options = Options {
        loose: false,
        include_prerelease: false,
    };

    /// Loose parsing, default prerelease rule: how npm reads dependency
    /// ranges.
    pub const LOOSE: Options = Options {
        loose: true,
        include_prerelease: false,
    };
}

/// Why a string is not a range.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RangeError {
    /// One space-separated piece of the range is not a comparator, even
    /// after desugaring. `comparator` is the piece as it stood when it was
    /// rejected (for example `^1.2.3.4`, or `>=1.2` rewritten from `>= 1.2`).
    #[error("invalid comparator {comparator:?} in range {range:?}")]
    InvalidComparator { comparator: String, range: String },
    /// A comparator has the right shape but its version is unusable: too
    /// long, or a number above the safe limit. Upper bounds are computed, so
    /// this also covers `^9007199254740991.0.0`, whose bound would be one
    /// past the limit.
    #[error("invalid version in comparator {comparator:?} of range {range:?}: {source}")]
    InvalidVersion {
        comparator: String,
        range: String,
        source: VersionError,
    },
    /// Loose parsing dropped every piece of the range: nothing in it was a
    /// comparator.
    #[error("invalid range: {range:?} contains no comparator")]
    Empty { range: String },
}

/// A comparison operator. An exact match prints as nothing: `1.2.3`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Eq,
    Lt,
    Lte,
    Gt,
    Gte,
}

impl Op {
    /// The operator as node-semver prints it.
    pub fn as_str(self) -> &'static str {
        match self {
            Op::Eq => "",
            Op::Lt => "<",
            Op::Lte => "<=",
            Op::Gt => ">",
            Op::Gte => ">=",
        }
    }

    pub(super) fn is_greater(self) -> bool {
        matches!(self, Op::Gt | Op::Gte)
    }

    pub(super) fn is_less(self) -> bool {
        matches!(self, Op::Lt | Op::Lte)
    }

    pub(super) fn is_inclusive(self) -> bool {
        matches!(self, Op::Lte | Op::Gte)
    }
}

/// One operator and version, or the comparator that matches anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comparator {
    op: Op,
    /// `None` is node-semver's `ANY`.
    version: Option<Version>,
    /// The printed form, kept because node-semver's own algorithms are
    /// written against it (`<0.0.0-0` is the empty set, `` is any).
    value: String,
}

impl Comparator {
    /// The comparator every version passes.
    pub(super) fn any() -> Self {
        Comparator {
            op: Op::Eq,
            version: None,
            value: String::new(),
        }
    }

    pub(super) fn new(op: Op, version: Version) -> Self {
        let value = format!("{}{}", op.as_str(), version.normalized());
        Comparator {
            op,
            version: Some(version),
            value,
        }
    }

    /// Parse one fully desugared comparator: an optional operator and a
    /// complete version, or the empty string.
    fn parse(comp: &str, options: Options, range: &str) -> Result<Self, RangeError> {
        let comp = js_split_whitespace(js_trim(comp)).join(" ");
        let p = patterns();
        let pattern = if options.loose {
            &p.comparator_loose
        } else {
            &p.comparator
        };
        let input: Vec<char> = comp.chars().collect();
        let Some(found) = pattern.match_at(&input, 0) else {
            return Err(RangeError::InvalidComparator {
                comparator: comp,
                range: range.to_owned(),
            });
        };
        let Some(version_text) = found.group(&input, 2).filter(|text| !text.is_empty()) else {
            return Ok(Comparator::any());
        };
        let op = match found.group(&input, 1).as_deref() {
            Some("<") => Op::Lt,
            Some("<=") => Op::Lte,
            Some(">") => Op::Gt,
            Some(">=") => Op::Gte,
            _ => Op::Eq,
        };
        match Version::parse_with(&version_text, options.loose) {
            Ok(version) => Ok(Comparator::new(op, version)),
            Err(source) => Err(RangeError::InvalidVersion {
                comparator: comp,
                range: range.to_owned(),
                source,
            }),
        }
    }

    pub fn op(&self) -> Op {
        self.op
    }

    /// The version compared against, or `None` for the comparator that
    /// matches anything.
    pub fn version(&self) -> Option<&Version> {
        self.version.as_ref()
    }

    /// Whether this is the comparator every version passes.
    pub fn is_any(&self) -> bool {
        self.version.is_none()
    }

    /// The printed form: operator then version, empty for "any".
    pub fn as_str(&self) -> &str {
        &self.value
    }

    /// `<0.0.0-0`: nothing sorts below the lowest prerelease of 0.0.0.
    pub(super) fn is_null_set(&self) -> bool {
        self.value == "<0.0.0-0"
    }

    /// Whether `version` passes this one comparison. No prerelease rule:
    /// that belongs to the set of comparators as a whole.
    pub fn test(&self, version: &Version) -> bool {
        let Some(mine) = &self.version else {
            return true;
        };
        let order = version.compare(mine);
        match self.op {
            Op::Eq => order == Ordering::Equal,
            Op::Lt => order == Ordering::Less,
            Op::Lte => order != Ordering::Greater,
            Op::Gt => order == Ordering::Greater,
            Op::Gte => order != Ordering::Less,
        }
    }
}

impl fmt::Display for Comparator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.value)
    }
}

/// One alternative of a range: comparators that must all hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ComparatorSet {
    pub(super) comparators: Vec<Comparator>,
    /// The text this set was parsed from, after build metadata is stripped.
    /// node-semver memoizes parsed sets under this key and its `subset`
    /// treats two sets that are the same cached object as trivially nested;
    /// the key is what lets that be reproduced. `None` for a set that
    /// upstream does not cache (one cut short at an empty-set comparator).
    pub(super) memo_key: Option<String>,
}

/// A parsed range: alternatives joined by `||`, each a list of comparators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Range {
    raw: String,
    options: Options,
    pub(super) set: Vec<ComparatorSet>,
}

impl Range {
    /// Parse a range strictly, with the default prerelease rule.
    pub fn parse(text: &str) -> Result<Self, RangeError> {
        Self::parse_with(text, Options::STRICT)
    }

    /// Parse a range with explicit options.
    ///
    /// The whole node-semver grammar is accepted: comparators (`<`, `<=`,
    /// `>`, `>=`, `=`), caret and tilde ranges, x-ranges and partial
    /// versions (`1`, `1.x`, `1.2.*`, `*`, the empty string), hyphen ranges
    /// and `||` unions, with whitespace allowed after an operator.
    pub fn parse_with(text: &str, options: Options) -> Result<Self, RangeError> {
        // Whitespace is reduced first; every later step relies on single
        // spaces.
        let collapsed = js_collapse_whitespace(text);
        let mut set = Vec::new();
        for part in collapsed.split("||") {
            let parsed = parse_comparator_set(js_trim(part), options, &collapsed)?;
            // An empty list means loose parsing threw the whole alternative
            // away; that is allowed unless it happens to all of them.
            if !parsed.comparators.is_empty() {
                set.push(parsed);
            }
        }
        if set.is_empty() {
            return Err(RangeError::Empty { range: collapsed });
        }
        if set.len() > 1 {
            // Drop alternatives that match nothing, keeping the first in
            // case they all do; and if any alternative is `*`, the range is.
            let first = set[0].clone();
            set.retain(|alternative| !alternative.comparators[0].is_null_set());
            if set.is_empty() {
                set.push(first);
            } else if set.len() > 1
                && let Some(any) = set
                    .iter()
                    .position(|c| c.comparators.len() == 1 && c.comparators[0].is_any())
            {
                let any = set.swap_remove(any);
                set = vec![any];
            }
        }
        Ok(Range {
            raw: text.to_owned(),
            options,
            set,
        })
    }

    /// The text this range was parsed from, untouched. A package manager
    /// that rewrites `package.json` or a lockfile writes this back, not the
    /// normalized form.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// The options the range was parsed with.
    pub fn options(&self) -> Options {
        self.options
    }

    /// The alternatives of the range; a version satisfies the range when it
    /// satisfies every comparator of at least one of them.
    pub fn comparators(&self) -> impl ExactSizeIterator<Item = &[Comparator]> {
        self.set.iter().map(|set| set.comparators.as_slice())
    }

    /// The desugared form, as node-semver's `range.range`: comparators
    /// joined by spaces, alternatives by `||`. The empty string for `*`.
    pub fn normalized(&self) -> String {
        let mut out = String::new();
        for (index, set) in self.set.iter().enumerate() {
            if index > 0 {
                out.push_str("||");
            }
            for (k, comparator) in set.comparators.iter().enumerate() {
                if k > 0 {
                    out.push(' ');
                }
                out.push_str(js_trim(comparator.as_str()));
            }
        }
        out
    }

    /// Whether `version` satisfies this range.
    ///
    /// Unless the range was parsed with
    /// [`include_prerelease`](Options::include_prerelease), a prerelease
    /// version satisfies an alternative only if, besides passing every
    /// comparator, one of those comparators names a prerelease of the same
    /// `major.minor.patch`: `^1.2.3-rc.1` admits `1.2.3-rc.2` but not
    /// `1.3.0-beta`.
    pub fn satisfied_by(&self, version: &Version) -> bool {
        self.set
            .iter()
            .any(|set| test_set(&set.comparators, version, self.options.include_prerelease))
    }

    /// The highest version in `versions` that satisfies the range, by
    /// [`Version::compare`]; among versions of equal precedence, the first.
    pub fn max_satisfying<'a>(
        &self,
        versions: impl IntoIterator<Item = &'a Version>,
    ) -> Option<&'a Version> {
        let mut max: Option<&Version> = None;
        for version in versions {
            if self.satisfied_by(version)
                && max.is_none_or(|current| current.compare(version) == Ordering::Less)
            {
                max = Some(version);
            }
        }
        max
    }

    /// The lowest version in `versions` that satisfies the range, by
    /// [`Version::compare`]; among versions of equal precedence, the first.
    pub fn min_satisfying<'a>(
        &self,
        versions: impl IntoIterator<Item = &'a Version>,
    ) -> Option<&'a Version> {
        let mut min: Option<&Version> = None;
        for version in versions {
            if self.satisfied_by(version)
                && min.is_none_or(|current| current.compare(version) == Ordering::Greater)
            {
                min = Some(version);
            }
        }
        min
    }
}

/// The normalized form ([`Range::normalized`]). Use [`Range::raw`] for the
/// text as written.
impl fmt::Display for Range {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.normalized())
    }
}

/// Whether `version` passes every comparator of one alternative, and the
/// prerelease rule.
pub(super) fn test_set(set: &[Comparator], version: &Version, include_prerelease: bool) -> bool {
    if !set.iter().all(|comparator| comparator.test(version)) {
        return false;
    }
    if version.is_prerelease() && !include_prerelease {
        // A prerelease is only wanted where the range itself mentions a
        // prerelease of the same major.minor.patch.
        return set.iter().any(|comparator| {
            comparator
                .version()
                .is_some_and(|allowed| allowed.is_prerelease() && allowed.same_tuple(version))
        });
    }
    true
}

/// Parse one `||` alternative into its comparators. `whole` is the complete
/// range, for error messages.
fn parse_comparator_set(
    range: &str,
    options: Options,
    whole: &str,
) -> Result<ComparatorSet, RangeError> {
    let p = patterns();
    // Build metadata never takes part in matching; strip it so it cannot
    // bleed into a version.
    let range = p.build_unbounded.replace_all(range, |_, _| String::new());
    let memo_key = range.clone();

    // `1.2.3 - 1.2.4` => `>=1.2.3 <=1.2.4`
    let hyphen = if options.loose {
        &p.hyphen_range_loose
    } else {
        &p.hyphen_range
    };
    let range = hyphen.replace_first(&range, |input, found| {
        let group = |index: usize| found.group(input, index);
        hyphen_replace(
            options.include_prerelease,
            [group(1), group(2), group(3), group(4), group(5)],
            [group(7), group(8), group(9), group(10), group(11)],
        )
    });
    // `> 1.2.3 < 1.2.5` => `>1.2.3 <1.2.5`
    let range = trim_comparator_whitespace(&range);
    // `~ 1.2.3` => `~1.2.3`
    let range = p.tilde_trim.replace_all(&range, |input, found| {
        format!("{}~", found.group(input, 1).unwrap_or_default())
    });
    // `^ 1.2.3` => `^1.2.3`
    let range = p.caret_trim.replace_all(&range, |input, found| {
        format!("{}^", found.group(input, 1).unwrap_or_default())
    });

    // The range is now trimmed and ready to be split into comparators.
    let desugared = range
        .split(' ')
        .map(|comp| desugar_comparator(comp, options))
        .collect::<Vec<_>>()
        .join(" ");
    let gte0 = if options.include_prerelease {
        &p.gte0_pre
    } else {
        &p.gte0
    };
    let mut pieces: Vec<String> = js_split_whitespace(&desugared)
        .into_iter()
        // `>=0.0.0` is equivalent to `*`.
        .map(|comp| gte0.replace_first(js_trim(comp), |_, _| String::new()))
        .collect();
    if options.loose {
        // In loose mode, anything that is not a comparator is thrown out.
        pieces.retain(|comp| p.comparator_loose.matches(comp));
    }

    let mut parsed = Vec::with_capacity(pieces.len());
    for piece in &pieces {
        parsed.push(Comparator::parse(piece, options, whole)?);
    }
    // An empty-set comparator makes the whole alternative empty; `*` adds
    // nothing next to another comparator; and no comparator is kept twice.
    let mut comparators: Vec<Comparator> = Vec::with_capacity(parsed.len());
    let mut seen: HashMap<String, usize> = HashMap::with_capacity(parsed.len());
    for comparator in parsed {
        if comparator.is_null_set() {
            return Ok(ComparatorSet {
                comparators: vec![comparator],
                memo_key: None,
            });
        }
        match seen.get(&comparator.value) {
            Some(&index) => comparators[index] = comparator,
            None => {
                seen.insert(comparator.value.clone(), comparators.len());
                comparators.push(comparator);
            }
        }
    }
    if comparators.len() > 1 {
        comparators.retain(|comparator| !comparator.is_any());
    }
    Ok(ComparatorSet {
        comparators,
        memo_key: Some(memo_key),
    })
}

/// `x`, `X`, `*` or missing: a wildcard component.
fn is_x(id: &Option<String>) -> bool {
    match id.as_deref() {
        None | Some("") => true,
        Some(id) => id.eq_ignore_ascii_case("x") || id == "*",
    }
}

fn or_empty(id: &Option<String>) -> &str {
    id.as_deref().unwrap_or("")
}

/// The replacement for a hyphen range. Each side is the matched text and
/// its major, minor, patch and prerelease.
///
/// `1.2 - 3.4.5` => `>=1.2.0 <=3.4.5`; `1.2.3 - 3.4` => `>=1.2.3 <3.5.0-0`
/// (any 3.4.x will do).
fn hyphen_replace(
    include_prerelease: bool,
    from: [Option<String>; 5],
    to: [Option<String>; 5],
) -> String {
    let z = if include_prerelease { "-0" } else { "" };
    let [from, f_major, f_minor, f_patch, f_pre] = from;
    let [to, t_major, t_minor, t_patch, t_pre] = to;
    let from = if is_x(&f_major) {
        String::new()
    } else if is_x(&f_minor) {
        format!(">={}.0.0{z}", or_empty(&f_major))
    } else if is_x(&f_patch) {
        format!(">={}.{}.0{z}", or_empty(&f_major), or_empty(&f_minor))
    } else if !or_empty(&f_pre).is_empty() {
        format!(">={}", or_empty(&from))
    } else {
        format!(">={}{z}", or_empty(&from))
    };
    let to = if is_x(&t_major) {
        String::new()
    } else if is_x(&t_minor) {
        format!("<{}.0.0-0", js_increment(or_empty(&t_major)))
    } else if is_x(&t_patch) {
        format!(
            "<{}.{}.0-0",
            or_empty(&t_major),
            js_increment(or_empty(&t_minor))
        )
    } else if !or_empty(&t_pre).is_empty() {
        format!(
            "<={}.{}.{}-{}",
            or_empty(&t_major),
            or_empty(&t_minor),
            or_empty(&t_patch),
            or_empty(&t_pre)
        )
    } else if include_prerelease {
        format!(
            "<{}.{}.{}-0",
            or_empty(&t_major),
            or_empty(&t_minor),
            js_increment(or_empty(&t_patch))
        )
    } else {
        format!("<={}", or_empty(&to))
    };
    js_trim(&format!("{from} {to}")).to_owned()
}

/// Turn one space-separated piece -- an x-range, tilde, caret, star or
/// plain comparator -- into plain comparators.
fn desugar_comparator(comp: &str, options: Options) -> String {
    let p = patterns();
    let comp = p.build.replace_first(comp, |_, _| String::new());
    let comp = map_pieces(js_trim(&comp), |c| replace_caret(c, options));
    let comp = map_pieces(js_trim(&comp), |c| replace_tilde(c, options));
    let comp = map_pieces(&comp, |c| replace_xrange(c, options));
    // `*` is AND-ed with everything else and the empty string already means
    // "any version", so a star is simply removed.
    p.star.replace_first(js_trim(&comp), |_, _| String::new())
}

fn map_pieces(comp: &str, f: impl Fn(&str) -> String) -> String {
    js_split_whitespace(comp)
        .into_iter()
        .map(f)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The major, minor, patch and prerelease groups of an x-range match that
/// start at group `first`.
fn xrange_groups(input: &[char], found: &super::re::Found, first: usize) -> [Option<String>; 4] {
    [
        found.group(input, first),
        found.group(input, first + 1),
        found.group(input, first + 2),
        found.group(input, first + 3),
    ]
}

/// `~`, `~>` => any; `~2`, `~2.x` => `>=2.0.0 <3.0.0-0`;
/// `~1.2`, `~1.2.x` => `>=1.2.0 <1.3.0-0`; `~1.2.3` => `>=1.2.3 <1.3.0-0`.
fn replace_tilde(comp: &str, options: Options) -> String {
    let p = patterns();
    let pattern = if options.loose {
        &p.tilde_loose
    } else {
        &p.tilde
    };
    // With prereleases included the lower bound is `-0`, the lowest
    // prerelease, so `~1.2` stays equivalent to the x-range `1.2.x`.
    let z = if options.include_prerelease { "-0" } else { "" };
    pattern.replace_first(comp, |input, found| {
        let [major, minor, patch, pre] = xrange_groups(input, found, 1);
        let (major_text, minor_text, patch_text) =
            (or_empty(&major), or_empty(&minor), or_empty(&patch));
        if is_x(&major) {
            String::new()
        } else if is_x(&minor) {
            format!(">={major_text}.0.0{z} <{}.0.0-0", js_increment(major_text))
        } else if is_x(&patch) {
            format!(
                ">={major_text}.{minor_text}.0{z} <{major_text}.{}.0-0",
                js_increment(minor_text)
            )
        } else if !or_empty(&pre).is_empty() {
            format!(
                ">={major_text}.{minor_text}.{patch_text}-{} <{major_text}.{}.0-0",
                or_empty(&pre),
                js_increment(minor_text)
            )
        } else {
            format!(
                ">={major_text}.{minor_text}.{patch_text} <{major_text}.{}.0-0",
                js_increment(minor_text)
            )
        }
    })
}

/// `^` => any; `^2`, `^2.x` => `>=2.0.0 <3.0.0-0`; `^1.2.3` =>
/// `>=1.2.3 <2.0.0-0`; and below 1.0.0 the leftmost non-zero number is the
/// one held fixed: `^0.1.2` => `>=0.1.2 <0.2.0-0`, `^0.0.1` =>
/// `>=0.0.1 <0.0.2-0`.
fn replace_caret(comp: &str, options: Options) -> String {
    let p = patterns();
    let pattern = if options.loose {
        &p.caret_loose
    } else {
        &p.caret
    };
    let z = if options.include_prerelease { "-0" } else { "" };
    pattern.replace_first(comp, |input, found| {
        let [major, minor, patch, pre] = xrange_groups(input, found, 1);
        let (major_text, minor_text, patch_text) =
            (or_empty(&major), or_empty(&minor), or_empty(&patch));
        if is_x(&major) {
            return String::new();
        }
        if is_x(&minor) {
            return format!(">={major_text}.0.0{z} <{}.0.0-0", js_increment(major_text));
        }
        if is_x(&patch) {
            return if major_text == "0" {
                format!(
                    ">={major_text}.{minor_text}.0{z} <{major_text}.{}.0-0",
                    js_increment(minor_text)
                )
            } else {
                format!(
                    ">={major_text}.{minor_text}.0{z} <{}.0.0-0",
                    js_increment(major_text)
                )
            };
        }
        let lower = if or_empty(&pre).is_empty() {
            format!(">={major_text}.{minor_text}.{patch_text}")
        } else {
            format!(
                ">={major_text}.{minor_text}.{patch_text}-{}",
                or_empty(&pre)
            )
        };
        let upper = if major_text != "0" {
            format!("<{}.0.0-0", js_increment(major_text))
        } else if minor_text != "0" {
            format!("<{major_text}.{}.0-0", js_increment(minor_text))
        } else {
            format!("<{major_text}.{minor_text}.{}-0", js_increment(patch_text))
        };
        format!("{lower} {upper}")
    })
}

/// `1.x` => `>=1.0.0 <2.0.0-0`; `>1.2` => `>=1.3.0`; `<=1.2` => `<1.3.0-0`;
/// `>*` => the empty set. A complete version is left as it is.
fn replace_xrange(comp: &str, options: Options) -> String {
    let comp = js_trim(comp);
    let p = patterns();
    let pattern = if options.loose {
        &p.xrange_loose
    } else {
        &p.xrange
    };
    pattern.replace_first(comp, |input, found| {
        let mut gtlt = found.group(input, 1).unwrap_or_default();
        let [major, minor, patch, _] = xrange_groups(input, found, 2);
        let x_major = is_x(&major);
        let x_minor = x_major || is_x(&minor);
        let x_patch = x_minor || is_x(&patch);
        // A wildcard may not be followed by a number: `x.1`, `1.x.2`.
        let wildcard_then_number = (x_major && !is_x(&minor))
            || (is_x(&minor) && !or_empty(&patch).is_empty() && !is_x(&patch));
        if wildcard_then_number {
            return comp.to_owned();
        }
        if gtlt == "=" && x_patch {
            gtlt.clear();
        }
        // With prereleases included, lower bounds start at `-0`.
        let mut pr = if options.include_prerelease { "-0" } else { "" };
        let mut major_text = or_empty(&major).to_owned();
        let mut minor_text = or_empty(&minor).to_owned();

        if x_major {
            if gtlt == ">" || gtlt == "<" {
                // Nothing is allowed.
                "<0.0.0-0".to_owned()
            } else {
                // Nothing is forbidden.
                "*".to_owned()
            }
        } else if !gtlt.is_empty() && x_patch {
            // Patch is a wildcard for certain; replace wildcards with 0.
            if x_minor {
                minor_text = "0".to_owned();
            }
            if gtlt == ">" {
                // `>1` => `>=2.0.0`; `>1.2` => `>=1.3.0`
                gtlt = ">=".to_owned();
                if x_minor {
                    major_text = js_increment(&major_text);
                    minor_text = "0".to_owned();
                } else {
                    minor_text = js_increment(&minor_text);
                }
            } else if gtlt == "<=" {
                // `<=0.7.x` is really `<0.8.0`: any 0.7.x should pass.
                gtlt = "<".to_owned();
                if x_minor {
                    major_text = js_increment(&major_text);
                } else {
                    minor_text = js_increment(&minor_text);
                }
            }
            if gtlt == "<" {
                pr = "-0";
            }
            format!("{gtlt}{major_text}.{minor_text}.0{pr}")
        } else if x_minor {
            format!(
                ">={major_text}.0.0{pr} <{}.0.0-0",
                js_increment(&major_text)
            )
        } else if x_patch {
            format!(
                ">={major_text}.{minor_text}.0{pr} <{major_text}.{}.0-0",
                js_increment(&minor_text)
            )
        } else {
            input[found.start()..found.end()].iter().collect()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normalized(text: &str, options: Options) -> Result<String, RangeError> {
        Range::parse_with(text, options).map(|range| range.normalized())
    }

    #[test]
    fn desugars_like_node_semver() {
        let strict = Options::STRICT;
        for (input, expected) in [
            ("^1.2.3", ">=1.2.3 <2.0.0-0"),
            ("^0.2.3", ">=0.2.3 <0.3.0-0"),
            ("^0.0.3", ">=0.0.3 <0.0.4-0"),
            ("^0.0", "<0.1.0-0"),
            ("~1.2", ">=1.2.0 <1.3.0-0"),
            ("~> 1", ">=1.0.0 <2.0.0-0"),
            ("1.x", ">=1.0.0 <2.0.0-0"),
            ("1.2.*", ">=1.2.0 <1.3.0-0"),
            ("*", ""),
            ("", ""),
            (">1", ">=2.0.0"),
            ("<=1.2", "<1.3.0-0"),
            (">= 1.2.3", ">=1.2.3"),
            ("^ 1.2", ">=1.2.0 <2.0.0-0"),
            ("1.2 - 3.4", ">=1.2.0 <3.5.0-0"),
            ("1.2.3 - 2", ">=1.2.3 <3.0.0-0"),
            ("1 || 2", ">=1.0.0 <2.0.0-0||>=2.0.0 <3.0.0-0"),
            ("1 || *", ""),
            (">*", "<0.0.0-0"),
            ("1.2.3+build", "1.2.3"),
        ] {
            assert_eq!(
                normalized(input, strict).as_deref(),
                Ok(expected),
                "{input}"
            );
        }
    }

    #[test]
    fn include_prerelease_lowers_the_bounds() {
        let options = Options {
            loose: false,
            include_prerelease: true,
        };
        assert_eq!(
            normalized("1.x", options).as_deref(),
            Ok(">=1.0.0-0 <2.0.0-0")
        );
        assert_eq!(
            normalized("1.2.3 - 2.0.0", options).as_deref(),
            Ok(">=1.2.3-0 <2.0.1-0")
        );
    }

    #[test]
    fn the_prerelease_rule() {
        let range = Range::parse("^1.2.3-rc.1").expect("valid");
        let v = |s: &str| Version::parse(s).expect("valid");
        assert!(range.satisfied_by(&v("1.2.3-rc.2")));
        assert!(range.satisfied_by(&v("1.5.0")));
        assert!(!range.satisfied_by(&v("1.3.0-beta")));
        let including = Range::parse_with(
            "^1.2.3-rc.1",
            Options {
                loose: false,
                include_prerelease: true,
            },
        )
        .expect("valid");
        assert!(including.satisfied_by(&v("1.3.0-beta")));
    }

    #[test]
    fn errors_are_typed() {
        assert!(matches!(
            Range::parse("not a range"),
            Err(RangeError::InvalidComparator { .. })
        ));
        assert!(matches!(
            Range::parse("^9007199254740991.0.0"),
            Err(RangeError::InvalidVersion {
                source: VersionError::ComponentTooLarge { .. },
                ..
            })
        ));
        assert!(matches!(
            Range::parse_with("not a range", Options::LOOSE),
            Err(RangeError::Empty { .. })
        ));
        // Loose parsing drops the noise when something is left.
        assert_eq!(
            normalized("1.2.3 nonsense", Options::LOOSE).as_deref(),
            Ok("1.2.3")
        );
    }

    #[test]
    fn raw_text_is_preserved() {
        let range = Range::parse("  ^1.2.3   ||  >= 2 ").expect("valid");
        assert_eq!(range.raw(), "  ^1.2.3   ||  >= 2 ");
        assert_eq!(range.to_string(), ">=1.2.3 <2.0.0-0||>=2.0.0");
    }

    #[test]
    fn max_and_min_take_the_first_of_equals() {
        let versions: Vec<Version> = ["1.0.0+a", "1.2.0+x", "1.2.0+y", "2.0.0", "1.0.0+b"]
            .iter()
            .map(|s| Version::parse(s).expect("valid"))
            .collect();
        let range = Range::parse("1.x").expect("valid");
        assert_eq!(
            range
                .max_satisfying(&versions)
                .map(Version::to_string)
                .as_deref(),
            Some("1.2.0+x")
        );
        assert_eq!(
            range
                .min_satisfying(&versions)
                .map(Version::to_string)
                .as_deref(),
            Some("1.0.0+a")
        );
        assert!(
            Range::parse("3.x")
                .expect("valid")
                .max_satisfying(&versions)
                .is_none()
        );
    }
}
