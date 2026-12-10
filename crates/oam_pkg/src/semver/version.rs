//! A single version: parsing, precedence and printing.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use super::js::{js_length, js_trim};
use super::patterns::patterns;

/// Longest version string node-semver will look at, in UTF-16 code units.
pub const MAX_LENGTH: usize = 256;

/// Largest value a major, minor or patch number may have:
/// `Number.MAX_SAFE_INTEGER`, 2^53 - 1.
pub const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Which of the three numbers of a version an error is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Component {
    Major,
    Minor,
    Patch,
}

impl fmt::Display for Component {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Component::Major => "major",
            Component::Minor => "minor",
            Component::Patch => "patch",
        })
    }
}

/// Why a string is not a version.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VersionError {
    /// The input is longer than [`MAX_LENGTH`] UTF-16 code units. It is not
    /// examined further.
    #[error("version is longer than {MAX_LENGTH} characters ({length})")]
    TooLong {
        /// The input's length in UTF-16 code units.
        length: usize,
    },
    /// The input does not have the shape of a version.
    #[error("invalid version: {input:?}")]
    Invalid {
        /// The input as given.
        input: String,
    },
    /// The input has the shape of a version but one of its three numbers is
    /// above [`MAX_SAFE_INTEGER`].
    #[error("invalid {component} version: {digits} is above {MAX_SAFE_INTEGER}")]
    ComponentTooLarge {
        component: Component,
        /// The offending number as written.
        digits: String,
    },
}

/// One dot-separated piece of a prerelease tag.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Identifier {
    /// All digits and below [`MAX_SAFE_INTEGER`]: compared as a number.
    Numeric(u64),
    /// Anything else, kept as written. This includes an all-digit identifier
    /// at or above [`MAX_SAFE_INTEGER`], which node-semver also keeps as a
    /// string (and then compares as a double, see [`Version::compare`]).
    Text(String),
}

impl fmt::Display for Identifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Identifier::Numeric(n) => write!(f, "{n}"),
            Identifier::Text(s) => f.write_str(s),
        }
    }
}

/// How two identifiers sort. All-digit identifiers are numbers and sort
/// before everything else; the rest sort as ASCII text.
fn compare_identifiers(a: &str, a_number: Option<f64>, b: &str, b_number: Option<f64>) -> Ordering {
    match (a_number, b_number) {
        // Finite by construction, so the comparison is total.
        (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.cmp(b),
    }
}

/// The numeric value of an all-digit string, as a double (`+id`).
fn digits_value(s: &str) -> Option<f64> {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse().ok()
    } else {
        None
    }
}

impl Identifier {
    fn number(&self) -> Option<f64> {
        match self {
            // Below 2^53: exact.
            Identifier::Numeric(n) => Some(*n as f64),
            Identifier::Text(s) => digits_value(s),
        }
    }

    fn text(&self) -> &str {
        match self {
            Identifier::Numeric(_) => "",
            Identifier::Text(s) => s,
        }
    }

    fn compare(&self, other: &Identifier) -> Ordering {
        compare_identifiers(self.text(), self.number(), other.text(), other.number())
    }
}

/// A parsed version: `major.minor.patch`, an optional prerelease tag and
/// optional build metadata.
///
/// Equality and hashing are structural: `1.0.0+a` and `1.0.0+b` are
/// different values. Precedence is a separate question, answered by
/// [`Version::compare`], which ignores build metadata as node-semver's
/// `compare` does. `Version` deliberately has no `Ord`: the two notions
/// disagree, and a sort should say which one it means
/// (`versions.sort_by(Version::compare)`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Vec<Identifier>,
    build: Vec<String>,
}

impl Version {
    /// Parse strictly: `1.2.3`, `v1.2.3`, with an optional `-prerelease` and
    /// `+build`, surrounding whitespace ignored. No leading zeros.
    pub fn parse(text: &str) -> Result<Self, VersionError> {
        Self::parse_with(text, false)
    }

    /// Parse the way npm reads versions out of the registry: also accepts a
    /// leading run of `v`, `=` and whitespace, leading zeros, and a
    /// prerelease tag with no hyphen (`1.2.3beta`).
    pub fn parse_loose(text: &str) -> Result<Self, VersionError> {
        Self::parse_with(text, true)
    }

    /// [`Version::parse`] or [`Version::parse_loose`], chosen at run time.
    pub fn parse_with(text: &str, loose: bool) -> Result<Self, VersionError> {
        let length = js_length(text);
        if length > MAX_LENGTH {
            return Err(VersionError::TooLong { length });
        }
        let invalid = || VersionError::Invalid {
            input: text.to_owned(),
        };
        let p = patterns();
        let input: Vec<char> = js_trim(text).chars().collect();
        let pattern = if loose { &p.loose } else { &p.full };
        let found = pattern.match_at(&input, 0).ok_or_else(invalid)?;

        let component = |index: usize, component: Component| {
            let digits = found.group(&input, index).ok_or_else(invalid)?;
            parse_component(&digits).ok_or(VersionError::ComponentTooLarge { component, digits })
        };
        let major = component(1, Component::Major)?;
        let minor = component(2, Component::Minor)?;
        let patch = component(3, Component::Patch)?;

        let prerelease = match found.group(&input, 4) {
            Some(tag) if !tag.is_empty() => tag.split('.').map(parse_identifier).collect(),
            _ => Vec::new(),
        };
        let build = match found.group(&input, 5) {
            Some(meta) if !meta.is_empty() => meta.split('.').map(str::to_owned).collect(),
            _ => Vec::new(),
        };
        Ok(Version {
            major,
            minor,
            patch,
            prerelease,
            build,
        })
    }

    pub fn major(&self) -> u64 {
        self.major
    }

    pub fn minor(&self) -> u64 {
        self.minor
    }

    pub fn patch(&self) -> u64 {
        self.patch
    }

    /// The prerelease identifiers, empty for a release.
    pub fn prerelease(&self) -> &[Identifier] {
        &self.prerelease
    }

    /// The build-metadata identifiers, empty when there are none.
    pub fn build(&self) -> &[String] {
        &self.build
    }

    /// Whether the version carries a prerelease tag.
    pub fn is_prerelease(&self) -> bool {
        !self.prerelease.is_empty()
    }

    /// The canonical text without build metadata: what node-semver calls
    /// `version` and what `semver.valid()` returns. This is the form npm
    /// writes to a lockfile.
    pub fn normalized(&self) -> String {
        let mut out = format!("{}.{}.{}", self.major, self.minor, self.patch);
        for (index, id) in self.prerelease.iter().enumerate() {
            out.push(if index == 0 { '-' } else { '.' });
            out.push_str(&id.to_string());
        }
        out
    }

    /// Precedence, as node-semver's `compare`: major, minor and patch as
    /// numbers; a prerelease sorts before its release; prerelease identifiers
    /// compare left to right, numbers before text and a shorter tag before a
    /// longer one it is a prefix of. Build metadata is ignored.
    ///
    /// This is a total preorder, so it is safe to sort with. That costs one
    /// knowing departure from node-semver, in a corner no real version
    /// reaches: all-digit identifiers at or above 2^53 compare as doubles
    /// (as upstream), and when two *different* ones round to the same double
    /// this comparison goes on to the next identifier, where upstream stops
    /// and reports a tie -- which makes upstream's order non-transitive.
    pub fn compare(&self, other: &Version) -> Ordering {
        self.major
            .cmp(&other.major)
            .then(self.minor.cmp(&other.minor))
            .then(self.patch.cmp(&other.patch))
            .then_with(|| self.compare_prerelease(other))
    }

    fn compare_prerelease(&self, other: &Version) -> Ordering {
        match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
            (true, true) => return Ordering::Equal,
            // Not having a prerelease is greater than having one.
            (false, true) => return Ordering::Less,
            (true, false) => return Ordering::Greater,
            (false, false) => {}
        }
        for (a, b) in self.prerelease.iter().zip(&other.prerelease) {
            let order = a.compare(b);
            if order != Ordering::Equal {
                return order;
            }
        }
        self.prerelease.len().cmp(&other.prerelease.len())
    }

    /// [`Version::compare`], then build metadata as a tie-break, as
    /// node-semver's `compareBuild`: identifiers left to right, numbers
    /// before text, no build metadata before some.
    pub fn compare_build(&self, other: &Version) -> Ordering {
        self.compare(other).then_with(|| {
            for (a, b) in self.build.iter().zip(&other.build) {
                let order = compare_identifiers(a, digits_value(a), b, digits_value(b));
                if order != Ordering::Equal {
                    return order;
                }
            }
            self.build.len().cmp(&other.build.len())
        })
    }

    /// `0.0.0`, or `0.0.0-0`, the lowest version there is.
    pub(super) fn lowest(prerelease: bool) -> Version {
        Version {
            major: 0,
            minor: 0,
            patch: 0,
            prerelease: if prerelease {
                vec![Identifier::Numeric(0)]
            } else {
                Vec::new()
            },
            build: Vec::new(),
        }
    }

    /// Whether the two versions have the same major, minor and patch.
    pub(super) fn same_tuple(&self, other: &Version) -> bool {
        self.major == other.major && self.minor == other.minor && self.patch == other.patch
    }
}

/// The canonical text including build metadata. Parsing it back (loosely)
/// gives an equal `Version`; [`Version::normalized`] is the same text
/// without the build metadata.
impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.normalized())?;
        for (index, id) in self.build.iter().enumerate() {
            f.write_str(if index == 0 { "+" } else { "." })?;
            f.write_str(id)?;
        }
        Ok(())
    }
}

impl FromStr for Version {
    type Err = VersionError;

    /// Strict parsing, as [`Version::parse`].
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Version::parse(s)
    }
}

/// A run of digits as a version number, or `None` above the safe limit.
fn parse_component(digits: &str) -> Option<u64> {
    let significant = digits.trim_start_matches('0');
    if significant.len() > 16 {
        return None;
    }
    let value: u64 = if significant.is_empty() {
        0
    } else {
        significant.parse().ok()?
    };
    (value <= MAX_SAFE_INTEGER).then_some(value)
}

/// node-semver turns an all-digit prerelease identifier into a number only
/// when it is strictly below `MAX_SAFE_INTEGER`; otherwise the text stays.
fn parse_identifier(id: &str) -> Identifier {
    if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
        let significant = id.trim_start_matches('0');
        if significant.len() <= 16 {
            let value: u64 = if significant.is_empty() {
                0
            } else {
                significant.parse().unwrap_or(u64::MAX)
            };
            if value < MAX_SAFE_INTEGER {
                return Identifier::Numeric(value);
            }
        }
    }
    Identifier::Text(id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_and_loose_disagree_where_node_semver_does() {
        assert!(Version::parse("1.2.3").is_ok());
        assert!(Version::parse(" v1.2.3 ").is_ok());
        assert!(Version::parse("=1.2.3").is_err());
        assert!(Version::parse_loose("=1.2.3").is_ok());
        assert!(Version::parse("01.2.3").is_err());
        assert_eq!(
            Version::parse_loose("01.2.3").map(|v| v.normalized()),
            Ok("1.2.3".to_owned())
        );
        assert!(Version::parse("1.2.3beta").is_err());
        assert_eq!(
            Version::parse_loose("1.2.3beta").map(|v| v.normalized()),
            Ok("1.2.3-beta".to_owned())
        );
        // A lone trailing hyphen is itself the identifier when loose.
        assert_eq!(
            Version::parse_loose("1.2.3-").map(|v| v.normalized()),
            Ok("1.2.3--".to_owned())
        );
    }

    #[test]
    fn errors_name_what_was_wrong() {
        assert_eq!(
            Version::parse("1.2"),
            Err(VersionError::Invalid {
                input: "1.2".to_owned()
            })
        );
        assert_eq!(
            Version::parse("1.9007199254740992.0"),
            Err(VersionError::ComponentTooLarge {
                component: Component::Minor,
                digits: "9007199254740992".to_owned()
            })
        );
        let long = format!("1.2.3-{}", "a".repeat(300));
        assert_eq!(
            Version::parse(&long),
            Err(VersionError::TooLong { length: 306 })
        );
        assert!(Version::parse("9007199254740991.0.0").is_ok());
    }

    #[test]
    fn precedence_ignores_build_and_equality_does_not() {
        let a = Version::parse("1.0.0+a").expect("valid");
        let b = Version::parse("1.0.0+b").expect("valid");
        assert_ne!(a, b);
        assert_eq!(a.compare(&b), Ordering::Equal);
        assert_eq!(a.compare_build(&b), Ordering::Less);
    }

    #[test]
    fn prerelease_ordering() {
        let order = [
            "1.0.0-0",
            "1.0.0-1",
            "1.0.0-10",
            "1.0.0-1a",
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0",
        ];
        for pair in order.windows(2) {
            let low = Version::parse(pair[0]).expect("valid");
            let high = Version::parse(pair[1]).expect("valid");
            assert_eq!(
                low.compare(&high),
                Ordering::Less,
                "{} < {}",
                pair[0],
                pair[1]
            );
            assert_eq!(high.compare(&low), Ordering::Greater);
        }
    }

    #[test]
    fn display_round_trips() {
        for text in [
            "1.2.3",
            "1.2.3-alpha.1",
            "1.2.3+build.5",
            "1.2.3-rc.0+sha.abc",
        ] {
            let v = Version::parse(text).expect("valid");
            assert_eq!(v.to_string(), text);
            assert_eq!(text.parse::<Version>(), Ok(v));
        }
        for text in ["v1.2.3-", "= 01.02.03beta+b", "1.2.3-007"] {
            let v = Version::parse_loose(text).expect("valid");
            assert_eq!(Version::parse_loose(&v.to_string()), Ok(v));
        }
    }
}
