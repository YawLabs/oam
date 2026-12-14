//! Dependency specifiers: what `lodash@^4`, `@scope/pkg`, `alias@npm:real@1`,
//! `user/repo`, `./dir` or `https://host/pkg.tgz` *is*.
//!
//! This is npm-package-arg's classification, decision for decision, because
//! the kind of a specifier is defined by the order npm asks its questions
//! in: `foo/bar` is a GitHub repository, `./foo/bar` a directory, `foo.tgz`
//! a tarball, `1.2.3` (as a spec) a version and `latest` a tag. Nothing is
//! fetched and no path is resolved; a [`Spec`] says what kind of thing was
//! asked for and carries the text.
//!
//! Registry specifiers -- versions, ranges, tags and `npm:` aliases of them
//! -- are parsed completely. Everything else comes back as its own
//! [`SpecKind`] variant holding the raw text, so that code which does not
//! support, say, git dependencies can refuse them by name instead of
//! mistaking them for something else.
//!
//! One deliberate addition to npm: the `workspace:` protocol of other
//! package managers. npm-package-arg rejects it as an unsupported URL
//! scheme; here it is [`SpecKind::Workspace`], again so it can be refused by
//! name.
//!
//! Derived from npm-package-arg and validate-npm-package-name (ISC licence,
//! copyright npm, Inc. and contributors).

mod hosted;
mod name;
mod uri;

use std::fmt;

pub use hosted::GitHost;
pub use name::{NameProblem, NameValidation, registry_path, scope_of, validate_name};

use crate::semver::js::js_trim;
use crate::semver::{Options, Range, Version};
use uri::{decode_uri_component, is_uri_component, parse_url};

/// Whose path syntax applies. npm classifies by the platform it runs on: a
/// backslash is a path separator, and so makes a spec a path, only on
/// Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Platform {
    Posix,
    Windows,
}

impl Platform {
    /// The platform this binary was built for.
    pub const HOST: Platform = if cfg!(windows) {
        Platform::Windows
    } else {
        Platform::Posix
    };
}

/// What is wrong with the part of a git spec after `#`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum GitFragmentProblem {
    #[error("cannot override existing semver range with a committish")]
    CommittishAfterRange,
    #[error("cannot override existing committish with a second committish")]
    SecondCommittish,
    #[error("cannot override existing committish with a semver range")]
    RangeAfterCommittish,
    #[error("cannot override existing semver range with a second semver range")]
    SecondRange,
    #[error("cannot override existing path with a second path")]
    SecondPath,
    /// The `semver:` range has a `%` escape that does not decode.
    #[error("the semver range is not validly percent-encoded")]
    MalformedEscape,
}

/// Why a string is not a usable dependency specifier.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SpecError {
    /// The name part cannot be a package name, not even a legacy one.
    #[error("invalid package name {name:?} of package {raw:?}: {}", join_problems(.problems))]
    InvalidPackageName {
        name: String,
        raw: String,
        problems: Vec<NameProblem>,
    },
    /// A registry spec that is neither a version nor a range has to be a
    /// dist-tag, and tags may not contain characters that need escaping in
    /// a URL.
    #[error(
        "invalid tag name {tag:?} of package {raw:?}: tags may not have any characters that encodeURIComponent encodes"
    )]
    InvalidTagName { tag: String, raw: String },
    /// A URL whose scheme npm does not install from.
    #[error("unsupported URL type {protocol:?}: {spec}")]
    UnsupportedProtocol { protocol: String, spec: String },
    /// Text that starts like a URL but does not parse as one.
    #[error("invalid URL: {spec}")]
    InvalidUrl { spec: String },
    /// `a@npm:b@npm:c`.
    #[error("nested aliases not supported: {raw}")]
    NestedAlias { raw: String },
    /// `a@npm:` followed by something that is not a registry spec, for
    /// example a path or a git URL. `kind` is what it was.
    #[error("aliases only work for registry deps, not a {kind} spec: {raw}")]
    AliasNotRegistry { kind: &'static str, raw: String },
    /// `a@npm:^1.2.3`: the alias names no package.
    #[error("aliases must have a name: {raw}")]
    AliasWithoutName { raw: String },
    /// The committish part of a git spec contradicts itself.
    #[error("invalid git spec {spec:?}: {problem}")]
    GitFragment {
        spec: String,
        problem: GitFragmentProblem,
    },
}

fn join_problems(problems: &[NameProblem]) -> String {
    problems
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// A git dependency. Carried, not interpreted: the URL is not normalized
/// and nothing is checked against a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSpec {
    /// The spec text as written (for `user/repo` shorthand, exactly that).
    pub raw: String,
    /// The known hosting service the spec points at, if it is one.
    pub host: Option<GitHost>,
    /// The commit, branch or tag after `#`.
    pub committish: Option<String>,
    /// The range of `#semver:<range>`, as text.
    pub range: Option<String>,
    /// The directory of `#path:<dir>`, with a leading slash.
    pub subdir: Option<String>,
}

/// What kind of thing a specifier asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecKind {
    /// An exact version from the registry (`1.2.3`, read loosely: `v1.2.3`
    /// and `=1.2.3` are versions too).
    Version(Version),
    /// A semver range from the registry, read loosely as npm does. An
    /// absent spec (`lodash`) is the range `*`.
    Range(Range),
    /// A dist-tag from the registry (`latest`, `next`).
    Tag(String),
    /// `npm:<name>@<spec>`: install the registry package described by the
    /// inner spec under the outer name. The inner spec is always a named
    /// version, range or tag.
    Alias(Box<Spec>),
    /// A git repository.
    Git(GitSpec),
    /// An `http:` or `https:` URL, taken to be a tarball. Carries the URL.
    Remote { url: String },
    /// A path to a tarball on disk (`.tgz`, `.tar.gz`, `.tar`). Carries the
    /// spec text as written, `file:` prefix included if there was one.
    File { path: String },
    /// A path to a directory on disk. Carries the spec text as written.
    Directory { path: String },
    /// The `workspace:` protocol. Carries the spec text as written.
    Workspace { spec: String },
}

impl SpecKind {
    /// A short lowercase name for the kind, for messages: npm's own type
    /// names, plus `workspace`.
    pub fn name(&self) -> &'static str {
        match self {
            SpecKind::Version(_) => "version",
            SpecKind::Range(_) => "range",
            SpecKind::Tag(_) => "tag",
            SpecKind::Alias(_) => "alias",
            SpecKind::Git(_) => "git",
            SpecKind::Remote { .. } => "remote",
            SpecKind::File { .. } => "file",
            SpecKind::Directory { .. } => "directory",
            SpecKind::Workspace { .. } => "workspace",
        }
    }

    /// Whether the package comes from a registry: a version, range, tag, or
    /// an alias of one.
    pub fn is_registry(&self) -> bool {
        matches!(
            self,
            SpecKind::Version(_) | SpecKind::Range(_) | SpecKind::Tag(_) | SpecKind::Alias(_)
        )
    }
}

/// A classified dependency specifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    raw: String,
    name: Option<String>,
    raw_spec: String,
    kind: SpecKind,
}

impl Spec {
    /// Classify a command-line style argument: `name`, `name@spec`,
    /// `@scope/name@spec`, or a bare spec with no name (a URL, a path,
    /// `user/repo`).
    pub fn parse(arg: &str, platform: Platform) -> Result<Spec, SpecError> {
        parse_arg(arg, platform, 0)
    }

    /// Classify a dependency as `package.json` states it: the name is the
    /// key, `spec` the value. Unlike [`Spec::parse`], nothing in `spec` is
    /// taken for a name.
    pub fn resolve(name: &str, spec: &str, platform: Platform) -> Result<Spec, SpecError> {
        let raw = if name.is_empty() {
            spec.to_owned()
        } else {
            format!("{name}@{spec}")
        };
        resolve((!name.is_empty()).then_some(name), spec, raw, platform, 0)
    }

    /// The text the spec was parsed from.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// The package name, when the spec has one. For an alias this is the
    /// name it is installed under; the registry name is the inner spec's.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// The scope of the name, `@scope`, if it is scoped.
    pub fn scope(&self) -> Option<&str> {
        self.name.as_deref().and_then(scope_of)
    }

    /// The name as it appears in a registry URL path (see
    /// [`registry_path`]).
    pub fn escaped_name(&self) -> Option<String> {
        self.name.as_deref().map(registry_path)
    }

    /// The part after the name, as written; `*` when there was none.
    pub fn raw_spec(&self) -> &str {
        &self.raw_spec
    }

    pub fn kind(&self) -> &SpecKind {
        &self.kind
    }

    /// For a registry spec, what to ask the registry for: the version,
    /// range or tag text, trimmed. `None` for an alias (ask its inner spec)
    /// and for everything that is not a registry spec.
    pub fn fetch_spec(&self) -> Option<&str> {
        match &self.kind {
            SpecKind::Version(_) | SpecKind::Range(_) | SpecKind::Tag(_) => {
                Some(js_trim(&self.raw_spec))
            }
            _ => None,
        }
    }
}

/// `name@spec` as it would be written again, or the bare spec when there is
/// no name.
impl fmt::Display for Spec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.name {
            Some(name) if !self.raw_spec.is_empty() => write!(f, "{name}@{}", self.raw_spec),
            Some(name) => f.write_str(name),
            None => f.write_str(&self.raw_spec),
        }
    }
}

/// How many `npm:` aliases deep a spec is followed before it is rejected as
/// nested without looking further. Two levels are already an error; the
/// allowance only decides which error a pathological input reports, while
/// keeping the recursion bounded.
const MAX_ALIAS_DEPTH: usize = 8;

/// npm-package-arg's `npa`: split an argument into name and spec.
fn parse_arg(arg: &str, platform: Platform, depth: usize) -> Result<Spec, SpecError> {
    // The first `@` past the first character ends the name; a leading
    // `@` is a scope.
    let name_ends_at = arg
        .char_indices()
        .skip(1)
        .find(|(_, c)| *c == '@')
        .map(|(index, _)| index);
    let name_part = name_ends_at.map_or(arg, |end| &arg[..end]);

    let (name, spec) = if is_url(arg) {
        (None, arg.to_owned())
    } else if is_scp_git(arg) {
        (None, format!("git+ssh://{arg}"))
    } else if !name_part.starts_with('@')
        && (has_slashes(name_part, platform) || is_file_type(name_part))
    {
        (None, arg.to_owned())
    } else if let Some(end) = name_ends_at {
        let spec = &arg[end + 1..];
        (
            Some(name_part),
            if spec.is_empty() { "*" } else { spec }.to_owned(),
        )
    } else if validate_name(arg).valid_for_install() {
        (Some(arg), "*".to_owned())
    } else {
        (None, arg.to_owned())
    };
    resolve(name, &spec, arg.to_owned(), platform, depth)
}

/// npm-package-arg's `resolve`: the questions, in npm's order.
fn resolve(
    name: Option<&str>,
    spec: &str,
    raw: String,
    platform: Platform,
    depth: usize,
) -> Result<Spec, SpecError> {
    if let Some(name) = name {
        let validation = validate_name(name);
        if !validation.valid_for_install() {
            return Err(SpecError::InvalidPackageName {
                name: name.to_owned(),
                raw,
                problems: validation.errors().to_vec(),
            });
        }
    }
    let kind = if is_file_spec(spec, platform) {
        from_file(spec)
    } else if is_alias_spec(spec) {
        from_alias(spec, &raw, platform, depth)?
    } else if let Some(hosted) = hosted::from_url(spec) {
        let attrs = git_attrs(hosted.committish.as_deref(), spec)?;
        SpecKind::Git(attrs.into_spec(spec, Some(hosted.host)))
    } else if !spec.is_empty() && is_url(spec) {
        from_url(spec)?
    } else if !spec.is_empty() && (has_slashes(spec, platform) || is_file_type(spec)) {
        from_file(spec)
    } else {
        from_registry(spec, &raw)?
    };
    Ok(Spec {
        raw,
        name: name.map(str::to_owned),
        raw_spec: spec.to_owned(),
        kind,
    })
}

/// `/^(?:git[+])?[a-z]+:/i`: a scheme, optionally prefixed `git+`.
fn is_url(s: &str) -> bool {
    let letters_then_colon = |s: &str| {
        let letters = s.bytes().take_while(u8::is_ascii_alphabetic).count();
        letters > 0 && s.as_bytes().get(letters) == Some(&b':')
    };
    letters_then_colon(s)
        || s.get(..4).is_some_and(|prefix| {
            prefix.eq_ignore_ascii_case("git+") && letters_then_colon(&s[4..])
        })
}

/// A JavaScript line terminator: what `.` does not match.
fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// `/^[^@]+@[^:.]+\.[^:]+:.+$/i`: scp-style git, `user@host.tld:path`.
fn is_scp_git(s: &str) -> bool {
    let Some((user, rest)) = s.split_once('@') else {
        return false;
    };
    if user.is_empty() {
        return false;
    }
    // The host up to its first dot, with no colon in it; then more host up
    // to the first colon; then a path.
    let Some((label, rest)) = rest.split_once('.') else {
        return false;
    };
    if label.is_empty() || label.contains(':') {
        return false;
    }
    let Some((domain, path)) = rest.split_once(':') else {
        return false;
    };
    !domain.is_empty() && !path.is_empty() && !path.contains(is_line_terminator)
}

/// `/[.](?:tgz|tar\.gz|tar)$/i`
fn is_file_type(s: &str) -> bool {
    let lowercase = s.to_ascii_lowercase();
    [".tgz", ".tar.gz", ".tar"]
        .iter()
        .any(|extension| lowercase.ends_with(extension))
}

fn has_slashes(s: &str, platform: Platform) -> bool {
    s.contains('/') || (platform == Platform::Windows && s.contains('\\'))
}

/// A `file:` URL, or text that starts like a path: `.`, `~/`, `/`, a drive
/// letter, and on Windows a backslash.
fn is_file_spec(spec: &str, platform: Platform) -> bool {
    if spec
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
    {
        return true;
    }
    let bytes = spec.as_bytes();
    match bytes.first() {
        Some(b'.' | b'/') => true,
        Some(b'\\') => platform == Platform::Windows,
        Some(b'~') => bytes.get(1) == Some(&b'/'),
        Some(first) => first.is_ascii_alphabetic() && bytes.get(1) == Some(&b':'),
        None => false,
    }
}

fn is_alias_spec(spec: &str) -> bool {
    spec.get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("npm:"))
}

fn from_file(spec: &str) -> SpecKind {
    if is_file_type(spec) {
        SpecKind::File {
            path: spec.to_owned(),
        }
    } else {
        SpecKind::Directory {
            path: spec.to_owned(),
        }
    }
}

fn from_alias(
    spec: &str,
    raw: &str,
    platform: Platform,
    depth: usize,
) -> Result<SpecKind, SpecError> {
    if depth >= MAX_ALIAS_DEPTH {
        return Err(SpecError::NestedAlias {
            raw: raw.to_owned(),
        });
    }
    let sub = parse_arg(&spec[4..], platform, depth + 1)?;
    if matches!(sub.kind, SpecKind::Alias(_)) {
        return Err(SpecError::NestedAlias {
            raw: raw.to_owned(),
        });
    }
    if !sub.kind.is_registry() {
        return Err(SpecError::AliasNotRegistry {
            kind: sub.kind.name(),
            raw: raw.to_owned(),
        });
    }
    if sub.name.is_none() {
        return Err(SpecError::AliasWithoutName {
            raw: raw.to_owned(),
        });
    }
    Ok(SpecKind::Alias(Box::new(sub)))
}

fn from_registry(raw_spec: &str, raw: &str) -> Result<SpecKind, SpecError> {
    let spec = js_trim(raw_spec);
    if let Ok(version) = Version::parse_loose(spec) {
        return Ok(SpecKind::Version(version));
    }
    if let Ok(range) = Range::parse_with(spec, Options::LOOSE) {
        return Ok(SpecKind::Range(range));
    }
    if !is_uri_component(spec) {
        return Err(SpecError::InvalidTagName {
            tag: spec.to_owned(),
            raw: raw.to_owned(),
        });
    }
    Ok(SpecKind::Tag(spec.to_owned()))
}

/// The committish, semver range and subdirectory of a git spec.
#[derive(Default)]
struct GitAttrs {
    committish: Option<String>,
    range: Option<String>,
    subdir: Option<String>,
}

impl GitAttrs {
    fn into_spec(self, raw: &str, host: Option<GitHost>) -> GitSpec {
        // An empty value is no value: upstream tests these for truthiness.
        let non_empty = |value: Option<String>| value.filter(|value| !value.is_empty());
        GitSpec {
            raw: raw.to_owned(),
            host,
            committish: non_empty(self.committish),
            range: non_empty(self.range),
            subdir: self.subdir,
        }
    }
}

/// Read the part of a git spec after `#`: `::`-separated items, each a bare
/// committish, `semver:<range>` or `path:<dir>`. Unknown keys are ignored,
/// as npm ignores them (with a warning).
fn git_attrs(fragment: Option<&str>, spec: &str) -> Result<GitAttrs, SpecError> {
    let mut attrs = GitAttrs::default();
    let Some(fragment) = fragment.filter(|fragment| !fragment.is_empty()) else {
        return Ok(attrs);
    };
    let fail = |problem| SpecError::GitFragment {
        spec: spec.to_owned(),
        problem,
    };
    let is_set = |value: &Option<String>| value.as_deref().is_some_and(|value| !value.is_empty());
    for part in fragment.split("::") {
        // An item with no colon is a committish.
        if !part.contains(':') {
            if is_set(&attrs.range) {
                return Err(fail(GitFragmentProblem::CommittishAfterRange));
            }
            if is_set(&attrs.committish) {
                return Err(fail(GitFragmentProblem::SecondCommittish));
            }
            attrs.committish = Some(part.to_owned());
            continue;
        }
        // `name:value`; anything after a second colon is dropped.
        let mut pieces = part.split(':');
        let key = pieces.next().unwrap_or("");
        let value = pieces.next().unwrap_or("");
        match key {
            "semver" => {
                if is_set(&attrs.committish) {
                    return Err(fail(GitFragmentProblem::RangeAfterCommittish));
                }
                if is_set(&attrs.range) {
                    return Err(fail(GitFragmentProblem::SecondRange));
                }
                attrs.range = Some(
                    decode_uri_component(value)
                        .ok_or_else(|| fail(GitFragmentProblem::MalformedEscape))?,
                );
            }
            "path" => {
                if attrs.subdir.is_some() {
                    return Err(fail(GitFragmentProblem::SecondPath));
                }
                attrs.subdir = Some(format!("/{value}"));
            }
            _ => {}
        }
    }
    Ok(attrs)
}

/// `/:[0-9]+(\/|$)/`: a colon, digits, then a slash or the end -- a port
/// number, not an scp-style user.
fn has_port_number(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.iter().enumerate().any(|(index, byte)| {
        if *byte != b':' {
            return false;
        }
        let digits = bytes[index + 1..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        digits > 0 && matches!(bytes.get(index + 1 + digits), None | Some(b'/'))
    })
}

/// `git+ssh://` specs are overloaded with scp-style ones
/// (`git+ssh://git@host:user/project.git#ref`), which are not URLs: there
/// is a colon where a URL would have a port. Returns the part before `#`
/// and the part after it, when the text has that shape.
fn split_scp_style(raw_spec: &str) -> Option<(&str, Option<&str>)> {
    let rest = raw_spec.strip_prefix("git+ssh://")?;
    let (head, fragment) = match rest.split_once('#') {
        Some((head, fragment)) => (head, Some(fragment)),
        None => (rest, None),
    };
    // Something, a colon, something.
    let colon = head.find(':')?;
    if colon == 0 || colon + 1 == head.len() {
        return None;
    }
    if fragment.is_some_and(|fragment| fragment.contains(is_line_terminator)) {
        return None;
    }
    Some((head, fragment))
}

fn from_url(raw_spec: &str) -> Result<SpecKind, SpecError> {
    if raw_spec.starts_with("git+ssh:")
        && let Some((head, fragment)) = split_scp_style(raw_spec)
        // All-digit "users" are really port numbers: `:1234`, `:1234/path`.
        && !has_port_number(head)
    {
        let attrs = git_attrs(fragment, raw_spec)?;
        return Ok(SpecKind::Git(attrs.into_spec(raw_spec, None)));
    }
    let invalid = || SpecError::InvalidUrl {
        spec: raw_spec.to_owned(),
    };
    // Case-folded like every other scheme check in this file (`is_url`,
    // `is_file_spec`, `is_alias_spec`).
    let git_file = raw_spec
        .get(..11)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("git+file://"));
    let parsed = if git_file {
        // A URL cannot hold a Windows path as it stands.
        parse_url(&raw_spec.replace('\\', "/"))
    } else {
        parse_url(raw_spec)
    }
    .ok_or_else(invalid)?;
    match parsed.protocol.as_str() {
        "git:" | "git+http:" | "git+https:" | "git+rsync:" | "git+ftp:" | "git+file:"
        | "git+ssh:" => {
            let attrs = git_attrs(parsed.hash.get(1..), raw_spec)?;
            Ok(SpecKind::Git(attrs.into_spec(raw_spec, None)))
        }
        "http:" | "https:" => Ok(SpecKind::Remote {
            url: raw_spec.to_owned(),
        }),
        "workspace:" => Ok(SpecKind::Workspace {
            spec: raw_spec.to_owned(),
        }),
        _ => Err(SpecError::UnsupportedProtocol {
            protocol: parsed.protocol,
            spec: raw_spec.to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(arg: &str) -> &'static str {
        match Spec::parse(arg, Platform::Posix) {
            Ok(spec) => spec.kind().name(),
            Err(_) => "error",
        }
    }

    #[test]
    fn registry_specs() {
        let spec = Spec::parse("lodash", Platform::Posix).expect("valid");
        assert_eq!(spec.name(), Some("lodash"));
        assert_eq!(spec.raw_spec(), "*");
        assert!(matches!(spec.kind(), SpecKind::Range(_)));

        let spec = Spec::parse("@types/node@^20.1.0", Platform::Posix).expect("valid");
        assert_eq!(spec.name(), Some("@types/node"));
        assert_eq!(spec.scope(), Some("@types"));
        assert_eq!(spec.escaped_name().as_deref(), Some("@types%2fnode"));
        assert_eq!(spec.fetch_spec(), Some("^20.1.0"));
        assert!(matches!(spec.kind(), SpecKind::Range(_)));

        assert_eq!(kind("lodash@4.17.21"), "version");
        assert_eq!(kind("lodash@v4.17.21"), "version");
        assert_eq!(kind("lodash@latest"), "tag");
        assert_eq!(kind("lodash@1 || 2"), "range");
        assert!(matches!(
            Spec::parse("lodash@not a tag", Platform::Posix),
            Err(SpecError::InvalidTagName { .. })
        ));
    }

    #[test]
    fn aliases() {
        let spec = Spec::parse("react17@npm:react@^17", Platform::Posix).expect("valid");
        assert_eq!(spec.name(), Some("react17"));
        let SpecKind::Alias(inner) = spec.kind() else {
            panic!("expected an alias, got {:?}", spec.kind());
        };
        assert_eq!(inner.name(), Some("react"));
        assert_eq!(inner.fetch_spec(), Some("^17"));

        assert!(matches!(
            Spec::parse("a@npm:b@npm:c", Platform::Posix),
            Err(SpecError::NestedAlias { .. })
        ));
        assert!(matches!(
            Spec::parse("a@npm:./dir", Platform::Posix),
            Err(SpecError::AliasNotRegistry {
                kind: "directory",
                ..
            })
        ));
        assert!(matches!(
            Spec::parse("a@npm:^1.2.3", Platform::Posix),
            Err(SpecError::AliasWithoutName { .. })
        ));
    }

    #[test]
    fn non_registry_kinds_are_told_apart() {
        assert_eq!(kind("user/repo"), "git");
        assert_eq!(kind("github:user/repo#v1"), "git");
        assert_eq!(kind("git+https://example.com/repo.git"), "git");
        // Scheme checks case-fold like every other URL check in this file.
        assert_eq!(kind("GIT+FILE:///abs/repo"), "git");
        assert_eq!(kind("git+file:///abs/repo"), "git");
        assert_eq!(
            kind("git+ssh://git@example.com:user/repo.git#semver:^1"),
            "git"
        );
        assert_eq!(kind("git@example.com:user/repo.git"), "git");
        assert_eq!(kind("https://example.com/pkg-1.0.0.tgz"), "remote");
        assert_eq!(kind("./pkg.tgz"), "file");
        assert_eq!(kind("pkg-1.0.0.tgz"), "file");
        assert_eq!(kind("file:../sibling"), "directory");
        assert_eq!(kind("./dir"), "directory");
        assert_eq!(kind("/abs/dir"), "directory");
        assert_eq!(kind("C:\\dir"), "directory");
        assert_eq!(kind("name@workspace:*"), "workspace");
        assert_eq!(kind("name@workspace:^1.0.0"), "workspace");
        assert_eq!(kind("ftp://example.com/pkg.tgz"), "error");
    }

    #[test]
    fn backslashes_are_paths_only_on_windows() {
        let windows = Spec::parse("dir\\pkg", Platform::Windows).expect("valid");
        assert!(matches!(windows.kind(), SpecKind::Directory { .. }));
        assert!(Spec::parse("dir\\pkg", Platform::Posix).is_err());
    }

    #[test]
    fn git_fragments() {
        let spec = Spec::parse("user/repo#semver:%5E1.2::path:packages/a", Platform::Posix)
            .expect("valid");
        let SpecKind::Git(git) = spec.kind() else {
            panic!("expected git, got {:?}", spec.kind());
        };
        assert_eq!(git.host, Some(GitHost::Github));
        assert_eq!(git.range.as_deref(), Some("^1.2"));
        assert_eq!(git.subdir.as_deref(), Some("/packages/a"));
        assert_eq!(git.committish, None);
        assert!(matches!(
            Spec::parse("user/repo#main::semver:1", Platform::Posix),
            Err(SpecError::GitFragment {
                problem: GitFragmentProblem::RangeAfterCommittish,
                ..
            })
        ));
    }

    #[test]
    fn package_json_entries() {
        let spec = Spec::resolve("left-pad", "^1.3.0", Platform::Posix).expect("valid");
        assert_eq!(spec.raw(), "left-pad@^1.3.0");
        assert_eq!(spec.to_string(), "left-pad@^1.3.0");
        assert!(matches!(
            Spec::resolve("Bad Name", "1.0.0", Platform::Posix),
            Err(SpecError::InvalidPackageName { .. })
        ));
    }
}
