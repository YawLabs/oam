//! `.npmrc`: where a registry is, and what credential to send it.
//!
//! npm's config is an ini file read from several places and merged, and this
//! is the subset a resolver needs:
//!
//! * `registry` -- the default registry URL.
//! * `@scope:registry` -- a per-scope override (`@acme:registry=https://...`).
//! * `//host/path/:_authToken` -- a bearer token, keyed by the URL PREFIX it
//!   may be sent to.
//! * `//host/path/:_auth` -- a base64 `user:password`, npm's older spelling.
//! * `${VAR}` / `${VAR?}` -- environment expansion, npm's own: set expands,
//!   unset without `?` stays LITERAL `${VAR}`, unset with `?` becomes empty.
//!
//! # Layering, and which value wins
//!
//! npm reads a project `.npmrc` (the nearest one walking up from the project
//! directory) and a user one (`$XDG_CONFIG_HOME/npm/npmrc`, else
//! `~/.npmrc`), and the PROJECT file wins. Environment expansion happens per
//! file, before the merge, so a `${TOKEN}` in the project file resolves the
//! same way whether or not the user file set it.
//!
//! [`Npmrc::layered`] does that merge; [`Npmrc::parse`] reads one file's text.
//!
//! # Credentials are scoped by URL prefix, and that is the whole point
//!
//! A token in `.npmrc` is scoped to a host (and optionally a path), never to
//! "the registry in general": `//npm.internal.example.com/:_authToken=x` may
//! only be sent to `https://npm.internal.example.com/...`, and never to
//! `registry.npmjs.org`. A scope's registry (`@acme:registry=...`) does NOT
//! inherit the default registry's token, because that is how a token leaks to
//! a host the user never authenticated against.
//!
//! [`Credential`] resolves this by URL: given the URL about to be requested,
//! it returns the credential whose key is the LONGEST matching prefix, or
//! none. Longest-prefix (not first-match) is npm's rule and the safer one --
//! a specific `//host/team/:_authToken` must beat a general `//host/:_authToken`.
//!
//! # What is NOT here
//!
//! `_authToken` and `_auth` only. `username`/`_password` (a legacy pair some
//! registries still want, which npm turns into basic auth), `cert`/`key`/`cafile`
//! client certificates, `proxy`/`https-proxy`/`noproxy`, `strict-ssl=false`,
//! `always-auth`, and per-project `_authToken` for a scope's registry are all
//! named gaps: a config that needs one of them gives a registry that answers
//! 401/403 rather than a request sent to the wrong place. Each is refused by
//! name where it would change behaviour, not silently ignored.
//!
//! Derived from npm's `config` (ini parsing and the `${}` expansion) and
//! pacote's `npm-registry-fetch` (the URL-prefix credential rule).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Why an `.npmrc` could not be used.
#[derive(Debug, thiserror::Error)]
pub enum NpmrcError {
    /// A value that has to be a URL is not one.
    #[error("{key} in .npmrc is not a usable registry URL: {value:?}")]
    BadRegistryUrl {
        /// The config key.
        key: String,
        /// The value as written.
        value: String,
    },
    /// A credential key (`_authToken`, `_auth`) that names no host: either a
    /// bare top-level key (npm 9+ refuses these too, ERR_INVALID_AUTH) or a
    /// `//host/...:` prefix with an empty host.
    #[error(
        ".npmrc has a credential key {key:?} with no host to scope it to; scope it to a registry as //<registry-host>/:_authToken"
    )]
    CredentialWithoutHost {
        /// The key as written.
        key: String,
    },
}

/// One credential, keyed by the URL prefix it may be sent to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credential {
    /// The `//host[:port]/path/` prefix, normalized to start with `//` and end
    /// with `/` so a prefix match cannot stop mid-segment.
    prefix: String,
    /// The `Authorization` header value (`Bearer <token>` or `Basic <b64>`).
    header: String,
}

impl Credential {
    /// The header this credential sends, for a caller that has already
    /// decided the credential applies.
    pub fn header(&self) -> &str {
        &self.header
    }

    /// The URL prefix this credential is scoped to.
    pub fn prefix(&self) -> &str {
        &self.prefix
    }
}

/// The parsed, layered configuration.
#[derive(Debug, Default, Clone)]
pub struct Npmrc {
    /// `registry`, the default registry URL.
    registry: Option<String>,
    /// `@scope:registry` overrides.
    scoped: BTreeMap<String, String>,
    /// `_authToken` / `_auth`, keyed by URL prefix, longest first.
    credentials: Vec<Credential>,
    /// Keys that were present and are known to be UNSUPPORTED, so a caller can
    /// warn about them by name instead of ignoring them silently.
    ignored: Vec<String>,
}

/// The config keys this module reads but deliberately does not implement.
///
/// Listed here rather than in prose so [`Npmrc::ignored_keys`] can name them:
/// a user whose project relies on `proxy=` deserves to hear that oam is not
/// honouring it, not to see a request go out unproxied.
const UNSUPPORTED_KEYS: &[&str] = &[
    "proxy",
    "https-proxy",
    "noproxy",
    "strict-ssl",
    "always-auth",
    "cafile",
    "ca",
    "cert",
    "key",
    "username",
    "_password",
    "local-address",
    "maxsockets",
    "fetch-retries",
    "fetch-retry-mintimeout",
    "fetch-retry-maxtimeout",
];

impl Npmrc {
    /// Reads one `.npmrc` text, expanding `${VAR}` against `env`.
    ///
    /// `env` is injected (a `&dyn Fn(&str) -> Option<String>`) so the parser is
    /// testable without touching the process environment -- and so a caller
    /// that wants a restricted environment can supply one.
    ///
    /// # Errors
    ///
    /// [`NpmrcError::BadRegistryUrl`] for a `registry=`/`@scope:registry=`
    /// value that is not an absolute http(s) URL, and
    /// [`NpmrcError::CredentialWithoutHost`] for a credential key that names
    /// no host.
    pub fn parse(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Npmrc, NpmrcError> {
        let mut npmrc = Npmrc::default();
        for (key, raw) in ini_entries(text) {
            let value = expand(&raw, env);
            let key_lower = key.to_ascii_lowercase();
            if key_lower == "registry" {
                npmrc.registry = Some(check_registry_url("registry", &value)?);
                continue;
            }
            if let Some(scope) = scope_of_registry_key(&key_lower) {
                let url = check_registry_url(&key, &value)?;
                npmrc.scoped.insert(scope, url);
                continue;
            }
            if let Some(credential) = credential_of(&key, &value)? {
                npmrc.credentials.push(credential);
                continue;
            }
            if UNSUPPORTED_KEYS.contains(&key_lower.as_str()) {
                npmrc.ignored.push(key_lower);
            }
        }
        // A repeated key in ONE file takes npm's ini rule: the LAST wins. A
        // `Vec` plus a stable sort would keep the FIRST (a stable sort
        // preserves input order among equal keys and `credential_for` takes
        // the first match), which is the opposite of npm -- so collapse to a
        // map keyed by prefix, where a later insert overwrites an earlier one.
        let mut by_prefix: BTreeMap<String, Credential> = BTreeMap::new();
        for credential in npmrc.credentials.drain(..) {
            by_prefix.insert(credential.prefix.clone(), credential);
        }
        npmrc.credentials = by_prefix.into_values().collect();
        // Longest prefix first, so `Credential::get` can take the first match
        // and get npm's rule (a specific key beats a general one).
        npmrc.credentials.sort_by(|a, b| {
            b.prefix
                .len()
                .cmp(&a.prefix.len())
                .then_with(|| a.prefix.cmp(&b.prefix))
        });
        npmrc.ignored.sort();
        npmrc.ignored.dedup();
        Ok(npmrc)
    }

    /// Merges a user config UNDER a project one, as npm does: the project file
    /// wins, key by key.
    ///
    /// The `registry` and every `@scope:registry` in `project` override
    /// `user`'s; credentials are the UNION (a project file that adds a token
    /// for a private host must not drop the user's token for another), with
    /// the project's entry winning where both scope the same prefix.
    pub fn merged(user: Npmrc, project: Npmrc) -> Npmrc {
        let mut credentials: BTreeMap<String, Credential> = BTreeMap::new();
        for credential in user.credentials {
            credentials.insert(credential.prefix.clone(), credential);
        }
        // Project entries overwrite the user's at an identical prefix.
        for credential in project.credentials {
            credentials.insert(credential.prefix.clone(), credential);
        }
        let mut credentials: Vec<Credential> = credentials.into_values().collect();
        credentials.sort_by(|a, b| {
            b.prefix
                .len()
                .cmp(&a.prefix.len())
                .then_with(|| a.prefix.cmp(&b.prefix))
        });

        let mut scoped = user.scoped;
        for (scope, url) in project.scoped {
            scoped.insert(scope, url);
        }

        let mut ignored = user.ignored;
        ignored.extend(project.ignored);
        ignored.sort();
        ignored.dedup();

        Npmrc {
            registry: project.registry.or(user.registry),
            scoped,
            credentials,
            ignored,
        }
    }

    /// Reads the user config, then the project one, and merges them.
    ///
    /// The project file is the nearest `.npmrc` walking up from
    /// `project_dir`; the user file is `$XDG_CONFIG_HOME/npm/npmrc` when that
    /// variable is an absolute path, else `<home>/.npmrc`. A missing file is
    /// not an error -- most projects have neither.
    ///
    /// `env` supplies both the expansion variables and the paths, so a test
    /// can build a whole config world without touching the process.
    pub fn layered(
        project_dir: &Path,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Npmrc, NpmrcError> {
        let user = match user_npmrc_path(env) {
            Some(path) => read_npmrc(&path, env)?,
            None => Npmrc::default(),
        };
        let project = match project_npmrc_path(project_dir) {
            Some(path) => read_npmrc(&path, env)?,
            None => Npmrc::default(),
        };
        Ok(Npmrc::merged(user, project))
    }

    /// The registry for `name`: a scope's own registry when the config names
    /// one, else the default.
    ///
    /// The scope is everything up to and including the first `/` of a scoped
    /// name (`@acme/cli` -> `@acme`). Returns `None` when the config names no
    /// registry at all, so a caller can fall back to
    /// [`crate::registry::DEFAULT_REGISTRY`].
    pub fn registry_for(&self, name: &str) -> Option<&str> {
        if let Some(scope) = scope_of_name(name)
            && let Some(url) = self.scoped.get(&scope)
        {
            return Some(url);
        }
        self.registry.as_deref()
    }

    /// The default registry, when the config names one.
    pub fn registry(&self) -> Option<&str> {
        self.registry.as_deref()
    }

    /// The credential for a URL, by longest matching prefix: npm's rule, and
    /// the one that keeps a specific `//host/team/:_authToken` from losing to
    /// a general `//host/:_authToken`.
    ///
    /// The match is on the URL with its scheme removed
    /// (`https://host/x` -> `//host/x`), so a credential written
    /// `//host/:_authToken` applies to `https://host/...` and to
    /// `http://host/...` alike -- npm keys credentials by host+path, not by
    /// scheme, and a prefix that included the scheme would silently fail to
    /// match after a redirect within the same host.
    ///
    /// The prefix must end at a `/` boundary: `//host/team/` does NOT match
    /// `//host/team-other/`, so a shared host cannot be tricked by a
    /// prefix-collision name.
    pub fn credential_for(&self, url: &str) -> Option<&Credential> {
        let target = host_prefix_of(url)?;
        self.credentials
            .iter()
            .find(|credential| target.starts_with(&credential.prefix))
    }

    /// Whether any credential is configured (for a caller that wants to say
    /// "no token was sent" rather than "the registry said no").
    pub fn has_credentials(&self) -> bool {
        !self.credentials.is_empty()
    }

    /// Config keys that were present and are not honoured, by name.
    pub fn ignored_keys(&self) -> &[String] {
        &self.ignored
    }
}

fn read_npmrc(path: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<Npmrc, NpmrcError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Npmrc::parse(&text, env),
        // A file that cannot be read is treated as absent: npm does the same,
        // and a permissions problem on a user config must not break an
        // unrelated install.
        Err(_) => Ok(Npmrc::default()),
    }
}

/// The project `.npmrc`: the nearest `.npmrc` at or above `start`.
///
/// npm stops at the first one it finds and does NOT read a user file's
/// project-specific entries again, which is what makes a monorepo's root
/// `.npmrc` the config for every package under it.
pub fn project_npmrc_path(start: &Path) -> Option<PathBuf> {
    let mut dir = Some(start.to_path_buf());
    while let Some(current) = dir {
        let candidate = current.join(".npmrc");
        if candidate.is_file() {
            return Some(candidate);
        }
        dir = current.parent().map(Path::to_path_buf);
    }
    None
}

/// The user `.npmrc`: `$XDG_CONFIG_HOME/npm/npmrc` when that variable is an
/// absolute path, else `<home>/.npmrc` with `<home>` from `HOME` then
/// `USERPROFILE`.
///
/// An EMPTY or relative `XDG_CONFIG_HOME` counts as unset, as the XDG spec
/// says -- `XDG_CONFIG_HOME=` taken as written would put the "user" config in
/// whatever directory oam happens to run in.
fn user_npmrc_path(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let absolute = |key: &str| {
        env(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
    };
    if let Some(xdg) = absolute("XDG_CONFIG_HOME") {
        return Some(xdg.join("npm").join("npmrc"));
    }
    absolute("HOME")
        .or_else(|| absolute("USERPROFILE"))
        .map(|home| home.join(".npmrc"))
}

/// The ini entries of `.npmrc`, in file order.
///
/// npm's ini dialect, as far as a config file needs: `key=value` lines, `#`
/// and `;` comments, blank lines, and continuations by a trailing backslash.
/// A `[section]` header is consumed and its name discarded -- npm's own
/// config has no sections, and a file that carries one is not misread as a
/// key. Leading whitespace on a key is trimmed; whitespace around the value
/// is trimmed; a value may be quoted with matching `"` or `'` and is then
/// taken verbatim.
fn ini_entries(text: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let mut continuation = String::new();
    for raw_line in text.lines() {
        // A line ending in `\` continues into the next one.
        let line = if let Some(prefix) = raw_line.strip_suffix('\\') {
            continuation.push_str(prefix);
            continue;
        } else {
            let mut joined = std::mem::take(&mut continuation);
            joined.push_str(raw_line);
            joined
        };
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            continue; // a section header; npm's config has none
        }
        let Some((key, value)) = line.split_once('=') else {
            continue; // a bare key with no value is not a setting npm reads
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        entries.push((key.to_owned(), unquote(value.trim())));
    }
    entries
}

/// A value in matching `"` or `'` quotes is taken verbatim; anything else is
/// returned as given (the whitespace already trimmed).
fn unquote(value: &str) -> String {
    let bytes = value.as_bytes();
    if bytes.len() >= 2
        && let (Some(first), Some(last)) = (bytes.first(), bytes.last())
        && (*first == b'"' || *first == b'\'')
        && first == last
    {
        return value[1..value.len() - 1].to_owned();
    }
    value.to_owned()
}

/// npm's `${VAR}` / `${VAR?}` expansion, measured against
/// `@npmcli/config/lib/env-replace.js` (npm 11):
///
/// * `${VAR}` becomes the variable's value when SET, and the LITERAL text
///   `${VAR}` when unset -- npm replaces with `$\{name}` (the backslash is
///   consumed, leaving the literal), it does not blank it out. This is why a
///   missing token shows up as the literal string in a request rather than as
///   an empty header: that is npm's behaviour, and reproducing it means a
///   misconfiguration is visible instead of silently sending nothing.
/// * `${VAR?}` becomes the value when set, and the EMPTY string when unset --
///   the `?` modifier is npm's way to ask for a blank fallback.
/// * A `$` not followed by `{` is a literal `$`.
///
/// npm has NO `${VAR-default}` form: starting to support one would diverge
/// from every lockfile npm writes and every `.npmrc` npm reads.
fn expand(text: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find("${") {
        out.push_str(&rest[..open]);
        let after = &rest[open + 2..];
        // npm's name class is `[^${}?]+`: a `?` or a brace ends the name, so
        // the first of either closes the expression.
        let end = after.find(['}', '?', '$', '{']);
        let Some(end) = end else {
            // No `}` at all: the `${` is literal, as npm's regex (which
            // requires a closing `}`) leaves it.
            out.push_str(&rest[open..]);
            return out;
        };
        if after.as_bytes()[end] != b'}' {
            // The name ended at a `?` (or a stray brace/dollar). Only `?}` is
            // npm's modifier; anything else is a literal `${` that the regex
            // would not have matched.
            if after[end..].starts_with("?}") {
                let name = &after[..end];
                // `${VAR?}` blanks an unset variable.
                if let Some(value) = env(name) {
                    out.push_str(&value);
                }
                rest = &after[end + 2..];
                continue;
            }
            out.push_str(&rest[open..]);
            return out;
        }
        let name = &after[..end];
        match env(name) {
            // Unset: npm leaves the expression as literal text, not empty.
            None => {
                out.push_str("${");
                out.push_str(name);
                out.push('}');
            }
            Some(value) => out.push_str(&value),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// The scope a `@scope:registry` key names (`@acme:registry` -> `@acme`), when
/// the key is one.
fn scope_of_registry_key(key_lower: &str) -> Option<String> {
    let scope = key_lower.strip_suffix(":registry")?;
    if !scope.starts_with('@') || scope.len() < 2 {
        return None;
    }
    Some(scope.to_owned())
}

/// The scope of a package name (`@acme/cli` -> `@acme`), for registry
/// selection. A name whose `@` is not at the start, or that has no `/`, has
/// no scope.
fn scope_of_name(name: &str) -> Option<String> {
    let rest = name.strip_prefix('@')?;
    let (scope, _) = rest.split_once('/')?;
    if scope.is_empty() {
        return None;
    }
    Some(format!("@{scope}"))
}

/// A `//host/...:_authToken` / `:_auth` key, as a [`Credential`]. `None` for
/// any other key.
///
/// The key is `//<host>[:port]/[path/]:_authToken`, npm's spelling: the
/// leading `//` marks it as host-scoped (so it is not the `_authToken` of a
/// context that has no host). The prefix is normalized to end with `/` so a
/// prefix match stops at a segment boundary.
fn credential_of(key: &str, value: &str) -> Result<Option<Credential>, NpmrcError> {
    // A bare `_authToken` / `_auth` (no `//host/:` prefix at all) has an empty
    // prefix, so it falls through to the host check below and is refused --
    // npm 9+ refuses it too (ERR_INVALID_AUTH), rather than guessing which
    // registry it belongs to.
    let (prefix, kind) = key.rsplit_once(':').unwrap_or(("", key));
    let kind_lower = kind.to_ascii_lowercase();
    let header = match kind_lower.as_str() {
        "_authtoken" => {
            if value.is_empty() {
                // An empty token is "no token", not a header with nothing in
                // it; npm treats it the same way.
                return Ok(None);
            }
            format!("Bearer {value}")
        }
        "_auth" => {
            if value.is_empty() {
                return Ok(None);
            }
            // `_auth` is already base64 (`user:password`); npm sends it as a
            // Basic header verbatim.
            format!("Basic {value}")
        }
        _ => return Ok(None),
    };
    // The prefix has to be host-scoped: `//host/[path/]`.
    let Some(host) = prefix.strip_prefix("//") else {
        return Err(NpmrcError::CredentialWithoutHost {
            key: key.to_owned(),
        });
    };
    if host.is_empty() {
        return Err(NpmrcError::CredentialWithoutHost {
            key: key.to_owned(),
        });
    }
    let mut normalized = format!("//{host}");
    if !normalized.ends_with('/') {
        normalized.push('/');
    }
    Ok(Some(Credential {
        prefix: normalized.to_ascii_lowercase(),
        header,
    }))
}

/// Whether `url` falls under the host/path `prefix` a credential is scoped to.
///
/// Exposed so a caller holding a credential and a URL can make the same check
/// [`Npmrc::credential_for`] makes internally, without re-deriving the
/// normalization. `prefix` must be the normalized form (`//host[:port]/path/`,
/// as [`Credential::prefix`] returns); `url` is any absolute http(s) URL.
pub fn url_matches_prefix(url: &str, prefix: &str) -> bool {
    host_prefix_of(url).is_some_and(|target| target.starts_with(prefix))
}

/// The `//host[:port]/path` part of a URL, lowercased and with the path
/// forced to end in `/` so a prefix match is segment-aligned. `None` for a
/// URL that is not http(s) or has no host.
fn host_prefix_of(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let (authority, path) = match rest.find('/') {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return None;
    }
    let mut prefix = format!("//{}", authority.to_ascii_lowercase());
    // Drop a query or fragment; only the path matters for scoping.
    let path = path.split(['?', '#']).next().unwrap_or(path);
    prefix.push_str(&path.to_ascii_lowercase());
    if !prefix.ends_with('/') {
        prefix.push('/');
    }
    Some(prefix)
}

/// Validates a registry URL: absolute http(s) with a host, no trailing slash.
fn check_registry_url(key: &str, value: &str) -> Result<String, NpmrcError> {
    let trimmed = value.trim_end_matches('/');
    let bad = || NpmrcError::BadRegistryUrl {
        key: key.to_owned(),
        value: value.to_owned(),
    };
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .ok_or_else(bad)?;
    if rest.is_empty() || rest.starts_with('/') {
        return Err(bad());
    }
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn env_of<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key: &str| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    /// The plain `registry=` line, and a trailing slash normalized away.
    #[test]
    fn registry_is_read_and_normalized() {
        let npmrc = Npmrc::parse("registry=https://npm.example.test/\n", &no_env).unwrap();
        assert_eq!(npmrc.registry(), Some("https://npm.example.test"));
    }

    /// A relative or hostless `registry=` is refused by name, so a
    /// misconfiguration is not a confusing 404 later.
    #[test]
    fn a_relative_registry_is_refused() {
        for bad in [
            "registry=registry.example.test",
            "registry=/npm",
            "registry=https://",
        ] {
            match Npmrc::parse(bad, &no_env) {
                Err(NpmrcError::BadRegistryUrl { .. }) => {}
                other => panic!("{bad:?} must be refused, got {other:?}"),
            }
        }
    }

    /// A `@scope:registry` overrides the default for that scope only.
    #[test]
    fn a_scoped_registry_overrides_only_its_scope() {
        let npmrc = Npmrc::parse(
            "registry=https://public.example.test\n@acme:registry=https://private.example.test\n",
            &no_env,
        )
        .unwrap();
        assert_eq!(
            npmrc.registry_for("@acme/cli"),
            Some("https://private.example.test")
        );
        assert_eq!(
            npmrc.registry_for("lodash"),
            Some("https://public.example.test"),
            "an unscoped package keeps the default"
        );
        assert_eq!(
            npmrc.registry_for("@other/x"),
            Some("https://public.example.test")
        );
    }

    /// A repeated key in ONE file follows npm's ini rule: the LAST wins. A
    /// stable sort over a `Vec` would have kept the FIRST, which is the
    /// opposite and would send a stale token.
    #[test]
    fn a_repeated_key_in_one_file_keeps_the_last() {
        let npmrc = Npmrc::parse(
            "//host.example.test/:_authToken=first\n\
             //host.example.test/:_authToken=second\n",
            &no_env,
        )
        .unwrap();
        assert_eq!(
            npmrc
                .credential_for("https://host.example.test/x")
                .map(Credential::header),
            Some("Bearer second"),
            "npm's ini rule is last-wins"
        );
    }

    /// `${VAR}` expands when set; when UNSET it stays LITERAL (npm's rule,
    /// measured against `env-replace.js`), and `${VAR?}` blanks it instead.
    #[test]
    fn environment_expansion() {
        let env = env_of(&[("TOKEN", "s3cret")]);
        let npmrc = Npmrc::parse(
            "//host.example.test/:_authToken=${TOKEN}\n\
             //blank.example.test/:_authToken=${MISSING?}\n\
             //literal.example.test/:_authToken=${MISSING}\n",
            &env,
        )
        .unwrap();
        // The expanded token is what goes on the wire.
        let credential = npmrc
            .credential_for("https://host.example.test/lodash")
            .expect("the expanded token applies");
        assert_eq!(credential.header(), "Bearer s3cret");
        // `${VAR?}` (the `?` modifier) is the blank fallback, so there is no
        // credential at all -- not a "Bearer " header.
        assert!(
            npmrc
                .credential_for("https://blank.example.test/x")
                .is_none(),
            "`${{VAR?}}` blanks an unset variable, so there is no token"
        );
        // Without the modifier an unset variable stays literal, which is
        // npm's behaviour: the header carries the literal text, so a
        // misconfiguration is visible rather than silently empty.
        assert_eq!(
            npmrc
                .credential_for("https://literal.example.test/x")
                .map(Credential::header),
            Some("Bearer ${MISSING}"),
            "an unset variable without `?` stays literal, as npm leaves it"
        );
    }

    /// A credential is sent only to the host it names -- never to a different
    /// registry, which is the leak this whole module exists to prevent.
    #[test]
    fn a_credential_never_leaves_its_host() {
        let npmrc = Npmrc::parse(
            "registry=https://registry.npmjs.org\n\
             //npm.internal.example.test/:_authToken=internal-token\n",
            &no_env,
        )
        .unwrap();
        assert!(
            npmrc
                .credential_for("https://npm.internal.example.test/@acme/pkg")
                .is_some(),
            "the internal host gets its token"
        );
        assert!(
            npmrc
                .credential_for("https://registry.npmjs.org/lodash")
                .is_none(),
            "the public registry must NEVER receive the internal token"
        );
    }

    /// A scope's registry does NOT inherit the default's token: the leak that
    /// a naive "send the registry's token" would cause.
    #[test]
    fn a_scoped_registry_does_not_inherit_the_default_token() {
        let npmrc = Npmrc::parse(
            "@acme:registry=https://private.example.test\n\
             //registry.npmjs.org/:_authToken=public-token\n",
            &no_env,
        )
        .unwrap();
        assert_eq!(
            npmrc.registry_for("@acme/cli"),
            Some("https://private.example.test")
        );
        assert!(
            npmrc
                .credential_for("https://private.example.test/@acme/cli")
                .is_none(),
            "the public token must not follow the scope to a private host"
        );
    }

    /// Longest prefix wins, and a prefix stops at a segment boundary, so a
    /// shared host cannot be tricked by a prefix-collision name.
    #[test]
    fn the_most_specific_prefix_wins_at_a_segment_boundary() {
        let npmrc = Npmrc::parse(
            "//host.example.test/:_authToken=general\n\
             //host.example.test/team/:_authToken=team\n",
            &no_env,
        )
        .unwrap();
        assert_eq!(
            npmrc
                .credential_for("https://host.example.test/team/pkg")
                .map(Credential::header),
            Some("Bearer team"),
            "the longer prefix wins"
        );
        assert_eq!(
            npmrc
                .credential_for("https://host.example.test/other/pkg")
                .map(Credential::header),
            Some("Bearer general")
        );
        // `team-other` is a DIFFERENT segment: the `team/` token must not
        // apply to it.
        assert_eq!(
            npmrc
                .credential_for("https://host.example.test/team-other/pkg")
                .map(Credential::header),
            Some("Bearer general"),
            "a prefix match stops at a `/`"
        );
    }

    /// `_auth` is sent as `Basic`, verbatim (it is already base64).
    #[test]
    fn the_older_basic_auth_key_is_sent_as_basic() {
        let npmrc = Npmrc::parse("//host.example.test/:_auth=dXNlcjpwYXNz\n", &no_env).unwrap();
        let credential = npmrc
            .credential_for("https://host.example.test/x")
            .expect("the basic credential applies");
        assert_eq!(credential.header(), "Basic dXNlcjpwYXNz");
    }

    /// The host:port in the key is honoured, and the scheme is ignored (a
    /// credential is keyed by host, not by scheme).
    #[test]
    fn a_port_is_part_of_the_prefix_and_the_scheme_is_not() {
        let npmrc = Npmrc::parse("//host.example.test:8443/:_authToken=t\n", &no_env).unwrap();
        assert!(
            npmrc
                .credential_for("http://host.example.test:8443/x")
                .is_some(),
            "the same host:port matches whatever the scheme"
        );
        assert!(
            npmrc
                .credential_for("https://host.example.test/x")
                .is_none(),
            "a different port does not match"
        );
    }

    /// An unsupported key is reported by name, so a proxy user is told rather
    /// than silently unproxied.
    #[test]
    fn unsupported_keys_are_named() {
        let npmrc = Npmrc::parse(
            "proxy=http://proxy.example.test\nstrict-ssl=false\nregistry=https://r.example.test\n",
            &no_env,
        )
        .unwrap();
        assert_eq!(npmrc.ignored_keys(), ["proxy", "strict-ssl"]);
    }

    /// Comments, blank lines, quotes, and a continuation are all handled.
    #[test]
    fn ini_syntax_is_handled() {
        let npmrc = Npmrc::parse(
            "# a comment\n\
             ; another\n\
             \n\
             registry=\"https://quoted.example.test/\"\n\
             //host.example.test/:_authToken=con\\\n\
             tinued\n",
            &no_env,
        )
        .unwrap();
        assert_eq!(npmrc.registry(), Some("https://quoted.example.test"));
        assert_eq!(
            npmrc
                .credential_for("https://host.example.test/x")
                .map(Credential::header),
            Some("Bearer continued")
        );
    }

    /// Layering: the project file wins for the registry, and the two files'
    /// credentials are a UNION (a project token must not drop the user's).
    #[test]
    fn project_wins_and_credentials_are_a_union() {
        let user = Npmrc::parse(
            "registry=https://user.example.test\n\
             //user-host.example.test/:_authToken=user-token\n",
            &no_env,
        )
        .unwrap();
        let project = Npmrc::parse(
            "registry=https://project.example.test\n\
             //project-host.example.test/:_authToken=project-token\n",
            &no_env,
        )
        .unwrap();
        let merged = Npmrc::merged(user, project);
        assert_eq!(merged.registry(), Some("https://project.example.test"));
        assert!(
            merged
                .credential_for("https://user-host.example.test/x")
                .is_some(),
            "the user's token survives a project file that adds another"
        );
        assert!(
            merged
                .credential_for("https://project-host.example.test/x")
                .is_some()
        );
    }

    /// A project file that re-scopes a prefix REPLACES the user's credential
    /// for that prefix, rather than sending both (which is impossible) or
    /// keeping the stale one.
    #[test]
    fn a_project_credential_replaces_a_user_one_at_the_same_prefix() {
        let user = Npmrc::parse("//host.example.test/:_authToken=user\n", &no_env).unwrap();
        let project = Npmrc::parse("//host.example.test/:_authToken=project\n", &no_env).unwrap();
        let merged = Npmrc::merged(user, project);
        assert_eq!(
            merged
                .credential_for("https://host.example.test/x")
                .map(Credential::header),
            Some("Bearer project")
        );
    }

    /// A credential key with no host is refused, not sent anywhere.
    #[test]
    fn a_credential_without_a_host_is_refused() {
        match Npmrc::parse("_authToken=abc\n", &no_env) {
            Err(NpmrcError::CredentialWithoutHost { key }) => assert_eq!(key, "_authToken"),
            other => panic!("expected a hostless-credential refusal, got {other:?}"),
        }
    }

    /// The project path walk finds the nearest `.npmrc`, and the user path
    /// prefers an absolute XDG base.
    #[test]
    fn paths_are_found_as_npm_finds_them() {
        let root = std::env::temp_dir().join(format!("oam-npmrc-{}", std::process::id()));
        let nested = root.join("packages").join("app");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(root.join(".npmrc"), "registry=https://r.example.test\n").unwrap();

        // From the nested dir, the root's .npmrc is the project one.
        assert_eq!(
            project_npmrc_path(&nested).map(|p| p.canonicalize().unwrap()),
            Some(root.join(".npmrc").canonicalize().unwrap())
        );
        std::fs::remove_dir_all(&root).ok();

        // XDG when absolute, else home. "Absolute" is per platform: on
        // Windows `/xdg` is root-relative (no drive) and is NOT absolute, so
        // the fixtures carry a drive there.
        let (xdg_dir, home_dir) = if cfg!(windows) {
            ("C:/xdg", "C:/home")
        } else {
            ("/xdg", "/home")
        };
        let home_npmrc = Some(PathBuf::from(home_dir).join(".npmrc"));
        let xdg_vars = [("XDG_CONFIG_HOME", xdg_dir), ("HOME", home_dir)];
        let xdg = env_of(&xdg_vars);
        assert_eq!(
            user_npmrc_path(&xdg),
            Some(PathBuf::from(xdg_dir).join("npm").join("npmrc"))
        );
        let home_vars = [("HOME", home_dir)];
        let home = env_of(&home_vars);
        assert_eq!(user_npmrc_path(&home), home_npmrc);
        // A relative XDG is ignored, as the spec says.
        let relative_vars = [("XDG_CONFIG_HOME", "xdg"), ("HOME", home_dir)];
        let relative = env_of(&relative_vars);
        assert_eq!(user_npmrc_path(&relative), home_npmrc);
        // So is a drive-less root-relative one on Windows.
        if cfg!(windows) {
            let rooted_vars = [("XDG_CONFIG_HOME", "/xdg"), ("HOME", home_dir)];
            let rooted = env_of(&rooted_vars);
            assert_eq!(user_npmrc_path(&rooted), home_npmrc);
        }
        assert_eq!(user_npmrc_path(&no_env), None);
    }

    /// The host prefix used for matching: scheme dropped, lowercased, query
    /// and fragment ignored, path forced to end in `/`.
    #[test]
    fn host_prefix_normalization() {
        assert_eq!(
            host_prefix_of("https://Host.Example.test/team/pkg?x=1"),
            Some("//host.example.test/team/pkg/".to_owned())
        );
        assert_eq!(
            host_prefix_of("http://host.example.test:8443"),
            Some("//host.example.test:8443/".to_owned())
        );
        assert_eq!(host_prefix_of("ftp://host/x"), None);
        assert_eq!(host_prefix_of("https:///x"), None);
    }
}
