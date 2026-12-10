//! npm's package-name rules (validate-npm-package-name) and the registry
//! path form of a name.
//!
//! There are two bars. A name is *valid for install* ("valid for old
//! packages") when nothing about it is an outright error: the registry holds
//! packages published under rules that have since been tightened, and they
//! must stay installable. A name is *valid as a new name* when it also
//! passes the current rules: lowercase, at most 214 characters, none of
//! `~'!()*`, not a Node core module name.

use std::fmt;

use super::uri::is_uri_component;
use crate::semver::js::{js_length, js_trim};

/// Names that are never a package.
const BLOCKED: [&str; 2] = ["node_modules", "favicon.ico"];

/// Node core module names, as validate-npm-package-name 7 lists them. A
/// package may not newly take one of these names.
const CORE_MODULES: [&str; 72] = [
    "_http_agent",
    "_http_client",
    "_http_common",
    "_http_incoming",
    "_http_outgoing",
    "_http_server",
    "_stream_duplex",
    "_stream_passthrough",
    "_stream_readable",
    "_stream_transform",
    "_stream_wrap",
    "_stream_writable",
    "_tls_common",
    "_tls_wrap",
    "assert",
    "assert/strict",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "dns/promises",
    "domain",
    "events",
    "fs",
    "fs/promises",
    "http",
    "http2",
    "https",
    "inspector",
    "inspector/promises",
    "module",
    "net",
    "os",
    "path",
    "path/posix",
    "path/win32",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "readline/promises",
    "repl",
    "stream",
    "stream/consumers",
    "stream/promises",
    "stream/web",
    "string_decoder",
    "sys",
    "timers",
    "timers/promises",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "util/types",
    "v8",
    "vm",
    "wasi",
    "worker_threads",
    "zlib",
    "node:sea",
    "node:sqlite",
    "node:test",
    "node:test/reporters",
];

/// One thing wrong with a package name. `Display` is npm's own wording.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NameProblem {
    /// The name is the empty string.
    Empty,
    /// The name, or the package part of a scoped name, starts with `.`.
    LeadingPeriod,
    /// The name starts with `-`.
    LeadingHyphen,
    /// The name starts with `_`.
    LeadingUnderscore,
    /// The name has whitespace at either end.
    SurroundingSpace,
    /// The name is one that can never be a package (`node_modules`,
    /// `favicon.ico`).
    Blocked(&'static str),
    /// The name has characters that would need escaping in a URL, or is not
    /// of the form `name` or `@scope/name`.
    NotUrlFriendly,
    /// The name is a Node core module name. Carries the name as given.
    CoreModule(String),
    /// The name is longer than 214 characters.
    TooLong,
    /// The name has uppercase letters.
    Uppercase,
    /// The name has one of `~'!()*`.
    SpecialCharacters,
}

impl fmt::Display for NameProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NameProblem::Empty => f.write_str("name length must be greater than zero"),
            NameProblem::LeadingPeriod => f.write_str("name cannot start with a period"),
            NameProblem::LeadingHyphen => f.write_str("name cannot start with a hyphen"),
            NameProblem::LeadingUnderscore => f.write_str("name cannot start with an underscore"),
            NameProblem::SurroundingSpace => {
                f.write_str("name cannot contain leading or trailing spaces")
            }
            NameProblem::Blocked(name) => write!(f, "{name} is not a valid package name"),
            NameProblem::NotUrlFriendly => {
                f.write_str("name can only contain URL-friendly characters")
            }
            NameProblem::CoreModule(name) => write!(f, "{name} is a core module name"),
            NameProblem::TooLong => {
                f.write_str("name can no longer contain more than 214 characters")
            }
            NameProblem::Uppercase => f.write_str("name can no longer contain capital letters"),
            NameProblem::SpecialCharacters => {
                f.write_str("name can no longer contain special characters (\"~'!()*\")")
            }
        }
    }
}

/// The verdict on a package name.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NameValidation {
    errors: Vec<NameProblem>,
    warnings: Vec<NameProblem>,
}

impl NameValidation {
    /// Whether a package of this name can be installed: no errors. Names
    /// that only break the newer rules pass.
    pub fn valid_for_install(&self) -> bool {
        self.errors.is_empty()
    }

    /// Whether a package may be created under this name today: no errors
    /// and no warnings.
    pub fn valid_as_new_name(&self) -> bool {
        self.errors.is_empty() && self.warnings.is_empty()
    }

    /// Problems that make the name unusable outright, in the order npm
    /// reports them. The same problem can appear twice, as it does in npm.
    pub fn errors(&self) -> &[NameProblem] {
        &self.errors
    }

    /// Problems that only rule the name out for a new package.
    pub fn warnings(&self) -> &[NameProblem] {
        &self.warnings
    }
}

/// Check a package name against npm's rules.
pub fn validate_name(name: &str) -> NameValidation {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    if name.is_empty() {
        errors.push(NameProblem::Empty);
    }
    if name.starts_with('.') {
        errors.push(NameProblem::LeadingPeriod);
    }
    if name.starts_with('-') {
        errors.push(NameProblem::LeadingHyphen);
    }
    if name.starts_with('_') {
        errors.push(NameProblem::LeadingUnderscore);
    }
    if js_trim(name) != name {
        errors.push(NameProblem::SurroundingSpace);
    }
    let lowercase = name.to_lowercase();
    for blocked in BLOCKED {
        if lowercase == blocked {
            errors.push(NameProblem::Blocked(blocked));
        }
    }

    // What used to be allowed, and still is for packages that exist.
    if CORE_MODULES.contains(&lowercase.as_str()) {
        warnings.push(NameProblem::CoreModule(name.to_owned()));
    }
    if js_length(name) > 214 {
        warnings.push(NameProblem::TooLong);
    }
    if lowercase != name {
        warnings.push(NameProblem::Uppercase);
    }
    let last_segment = name.rsplit('/').next().unwrap_or(name);
    if last_segment
        .chars()
        .any(|c| matches!(c, '~' | '\'' | '!' | '(' | ')' | '*'))
    {
        warnings.push(NameProblem::SpecialCharacters);
    }

    if !is_uri_component(name) {
        // Maybe it is a scoped name, `@user/package`: the one place a slash
        // (and the `@`) is allowed.
        if let Some((user, package)) = split_scoped(name) {
            if package.starts_with('.') {
                errors.push(NameProblem::LeadingPeriod);
            }
            if user.is_some_and(is_uri_component) && is_uri_component(package) {
                return NameValidation { errors, warnings };
            }
        }
        errors.push(NameProblem::NotUrlFriendly);
    }
    NameValidation { errors, warnings }
}

/// npm's `^(?:@([^/]+?)[/])?([^/]+?)$`: an optional `@scope/` and a name
/// with no slash in it. `None` when the text has neither shape.
fn split_scoped(name: &str) -> Option<(Option<&str>, &str)> {
    if let Some(rest) = name.strip_prefix('@')
        && let Some((user, package)) = rest.split_once('/')
        && !user.is_empty()
        && !package.is_empty()
        && !package.contains('/')
    {
        return Some((Some(user), package));
    }
    (!name.is_empty() && !name.contains('/')).then_some((None, name))
}

/// The scope of a scoped name, `@scope` with its `@`; `None` for an
/// unscoped name.
pub fn scope_of(name: &str) -> Option<&str> {
    if !name.starts_with('@') {
        return None;
    }
    // npm takes everything before the first slash, and a name that reaches
    // here has been validated, so a scoped one has a slash.
    name.find('/').map(|slash| &name[..slash])
}

/// A package name as it appears in a registry URL path: the slash of a
/// scoped name becomes `%2f` (`@scope%2fname`), everything else is left
/// alone. This is npm's `escapedName`; the packument of `@scope/name` lives
/// at `<registry>/@scope%2fname`.
pub fn registry_path(name: &str) -> String {
    name.replacen('/', "%2f", 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_bars() {
        let ok = validate_name("some-package");
        assert!(ok.valid_for_install() && ok.valid_as_new_name());

        let legacy = validate_name("JSONStream");
        assert!(legacy.valid_for_install());
        assert!(!legacy.valid_as_new_name());
        assert_eq!(legacy.warnings(), [NameProblem::Uppercase]);

        let core = validate_name("http");
        assert!(core.valid_for_install() && !core.valid_as_new_name());
        assert_eq!(core.warnings()[0].to_string(), "http is a core module name");

        let bad = validate_name(" leading-space");
        assert!(!bad.valid_for_install());
        assert_eq!(
            bad.errors(),
            [NameProblem::SurroundingSpace, NameProblem::NotUrlFriendly]
        );
    }

    #[test]
    fn scoped_names() {
        assert!(validate_name("@scope/name").valid_as_new_name());
        assert!(!validate_name("@scope/name/extra").valid_for_install());
        assert!(!validate_name("@scope").valid_for_install());
        assert!(!validate_name("@/name").valid_for_install());
        assert_eq!(
            validate_name("@scope/.name").errors(),
            [NameProblem::LeadingPeriod]
        );
        assert_eq!(scope_of("@scope/name"), Some("@scope"));
        assert_eq!(scope_of("name"), None);
    }

    #[test]
    fn registry_path_encodes_the_scope_slash() {
        assert_eq!(registry_path("lodash"), "lodash");
        assert_eq!(registry_path("@types/node"), "@types%2fnode");
    }
}
