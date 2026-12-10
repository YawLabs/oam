//! Recognising a repository on a known git host, as hosted-git-info's
//! `fromUrl` does for npm.
//!
//! npm asks this question before any other URL test, and the answer decides
//! the kind of a spec: `https://github.com/user/repo` is a git dependency
//! while `https://github.com/user/repo/archive/v1.tar.gz` is a remote
//! tarball, and `user/repo` is GitHub while `./user/repo` is a directory.
//! Only the yes/no (plus which host, and the committish) is kept; the URL
//! templates hosted-git-info also provides belong to fetching.
//!
//! Derived from hosted-git-info (ISC licence, copyright npm, Inc.).

use super::uri::{ParsedUrl, decode_uri_component, parse_url};
use crate::semver::js::is_js_whitespace;

/// A git hosting service npm knows the URL layout of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitHost {
    Github,
    Bitbucket,
    Gitlab,
    Gist,
    Sourcehut,
}

impl GitHost {
    /// The host's name as hosted-git-info spells it, which is also its
    /// shortcut prefix (`github:user/repo`).
    pub fn as_str(self) -> &'static str {
        match self {
            GitHost::Github => "github",
            GitHost::Bitbucket => "bitbucket",
            GitHost::Gitlab => "gitlab",
            GitHost::Gist => "gist",
            GitHost::Sourcehut => "sourcehut",
        }
    }

    fn by_shortcut(protocol: &str) -> Option<GitHost> {
        Some(match protocol {
            "github:" => GitHost::Github,
            "bitbucket:" => GitHost::Bitbucket,
            "gitlab:" => GitHost::Gitlab,
            "gist:" => GitHost::Gist,
            "sourcehut:" => GitHost::Sourcehut,
            _ => return None,
        })
    }

    fn by_domain(domain: &str) -> Option<GitHost> {
        Some(match domain {
            "github.com" => GitHost::Github,
            "bitbucket.org" => GitHost::Bitbucket,
            "gitlab.com" => GitHost::Gitlab,
            "gist.github.com" => GitHost::Gist,
            "git.sr.ht" => GitHost::Sourcehut,
            _ => return None,
        })
    }

    /// The URL schemes under which the host's domain is taken for a
    /// repository.
    fn protocols(self) -> &'static [&'static str] {
        match self {
            GitHost::Github => &["git:", "http:", "git+ssh:", "git+https:", "ssh:", "https:"],
            GitHost::Bitbucket | GitHost::Gitlab => &["git+ssh:", "git+https:", "ssh:", "https:"],
            GitHost::Gist => &["git:", "git+ssh:", "git+https:", "ssh:", "https:"],
            GitHost::Sourcehut => &["git+ssh:", "https:"],
        }
    }

    /// The committish of a repository URL on this host, or `None` when the
    /// path is not a repository (an archive download, a raw file, too few
    /// segments). An absent committish is JavaScript's `undefined`.
    fn extract(self, url: &ParsedUrl) -> Option<Extracted> {
        let fragment = || Some(url.hash.get(1..).unwrap_or("").to_owned());
        let strip_git = |project: &str| project.strip_suffix(".git").unwrap_or(project).to_owned();
        let mut segments = url.pathname.split('/').skip(1);
        match self {
            GitHost::Github => {
                let user = segments.next().unwrap_or("");
                let project = strip_git(segments.next().unwrap_or(""));
                let kind = segments.next().unwrap_or("");
                let mut committish = segments.next().map(str::to_owned);
                if !kind.is_empty() && kind != "tree" {
                    return None;
                }
                if kind.is_empty() {
                    committish = fragment();
                }
                if user.is_empty() || project.is_empty() {
                    return None;
                }
                Some(Extracted {
                    user: Some(user.to_owned()),
                    project,
                    committish,
                })
            }
            GitHost::Bitbucket | GitHost::Sourcehut => {
                let user = segments.next().unwrap_or("");
                let project = strip_git(segments.next().unwrap_or(""));
                let aux = segments.next().unwrap_or("");
                // A tarball download, not a repository.
                let download = match self {
                    GitHost::Bitbucket => "get",
                    _ => "archive",
                };
                if aux == download || user.is_empty() || project.is_empty() {
                    return None;
                }
                Some(Extracted {
                    user: Some(user.to_owned()),
                    project,
                    committish: fragment(),
                })
            }
            GitHost::Gitlab => {
                let path = url.pathname.get(1..).unwrap_or("");
                if path.contains("/-/") || path.contains("/archive.tar.gz") {
                    return None;
                }
                // Everything before the last segment is the (possibly
                // nested) group.
                let (user, project) = path.rsplit_once('/').unwrap_or(("", path));
                let project = strip_git(project);
                if user.is_empty() || project.is_empty() {
                    return None;
                }
                Some(Extracted {
                    user: Some(user.to_owned()),
                    project,
                    committish: fragment(),
                })
            }
            GitHost::Gist => {
                let mut user = Some(segments.next().unwrap_or(""));
                let mut project = segments.next().unwrap_or("");
                let aux = segments.next().unwrap_or("");
                if aux == "raw" {
                    return None;
                }
                if project.is_empty() {
                    // A gist addressed by id alone.
                    project = user.filter(|user| !user.is_empty())?;
                    user = None;
                }
                Some(Extracted {
                    user: user.map(str::to_owned),
                    project: strip_git(project),
                    committish: fragment(),
                })
            }
        }
    }
}

struct Extracted {
    user: Option<String>,
    project: String,
    committish: Option<String>,
}

/// A spec recognised as a repository on a known host.
pub(super) struct Hosted {
    pub(super) host: GitHost,
    /// The part after `#`, percent-decoded; `None` or empty when absent.
    pub(super) committish: Option<String>,
}

/// hosted-git-info's `fromUrl`: `None` when `giturl` is not a repository on
/// a host npm knows.
pub(super) fn from_url(giturl: &str) -> Option<Hosted> {
    if giturl.is_empty() {
        return None;
    }
    let corrected = if is_github_shorthand(giturl) {
        format!("github:{giturl}")
    } else {
        giturl.to_owned()
    };
    let parsed = parse_git_url(&corrected)?;

    if let Some(host) = GitHost::by_shortcut(&parsed.protocol) {
        // `github:user/repo#committish`. Any auth before an `@` is ignored.
        let mut pathname = parsed
            .pathname
            .strip_prefix('/')
            .unwrap_or(&parsed.pathname);
        if let Some(at) = pathname.find('@') {
            pathname = &pathname[at + 1..];
        }
        // The pieces are decoded only to learn whether they can be: a
        // malformed escape means this is not a hosted repository after all.
        match pathname.rsplit_once('/') {
            Some((user, project)) => {
                decode_uri_component(user)?;
                decode_uri_component(project)?;
            }
            None => {
                decode_uri_component(pathname)?;
            }
        }
        let committish = match parsed.hash.get(1..) {
            Some(fragment) if !parsed.hash.is_empty() => Some(decode_uri_component(fragment)?),
            _ => None,
        };
        return Some(Hosted { host, committish });
    }

    let domain = parsed
        .hostname
        .strip_prefix("www.")
        .unwrap_or(&parsed.hostname);
    let host = GitHost::by_domain(domain)?;
    if !host.protocols().contains(&parsed.protocol.as_str()) {
        return None;
    }
    let extracted = host.extract(&parsed)?;
    if let Some(user) = extracted.user.as_deref().filter(|user| !user.is_empty()) {
        decode_uri_component(user)?;
    }
    decode_uri_component(&extracted.project)?;
    // A GitHub `/tree` URL with nothing after it has no committish segment;
    // upstream decodes the missing value and gets the text "undefined".
    let committish = match extracted.committish {
        Some(committish) => decode_uri_component(&committish)?,
        None => "undefined".to_owned(),
    };
    Some(Hosted {
        host,
        committish: Some(committish),
    })
}

/// Whether `arg` looks like GitHub shorthand, `user/repo` or
/// `user/repo#committish`.
fn is_github_shorthand(arg: &str) -> bool {
    let first_hash = arg.find('#');
    let first_slash = arg.find('/');
    let second_slash = match first_slash {
        Some(slash) => arg[slash + 1..].find('/').map(|index| slash + 1 + index),
        None => None,
    };
    let first_colon = arg.find(':');
    let first_space = arg.find(is_js_whitespace);
    let first_at = arg.find('@');

    // "Only after the hash": absent, or past the start of a committish.
    let only_after_hash = |position: Option<usize>| match (position, first_hash) {
        (None, _) => true,
        (Some(position), Some(hash)) => position > hash,
        (Some(_), None) => false,
    };
    // It must include a slash, since repositories are user/project, but not
    // start with one: that is an absolute path.
    let has_slash = first_slash.is_some_and(|slash| slash > 0);
    let does_not_end_with_slash = match first_hash {
        Some(hash) => !arg[..hash].ends_with('/'),
        None => !arg.ends_with('/'),
    };
    // A leading `.` is a relative path, an `@` a scoped package, a `:` a
    // protocol.
    let does_not_start_with_dot = !arg.starts_with('.');

    only_after_hash(first_space)
        && has_slash
        && does_not_end_with_slash
        && does_not_start_with_dot
        && only_after_hash(first_at)
        && only_after_hash(first_colon)
        && only_after_hash(second_slash)
}

/// hosted-git-info's `parseUrl`: the URL as given once it has a protocol,
/// or failing that with an scp-style `host:path` rewritten to `host/path`.
fn parse_git_url(giturl: &str) -> Option<ParsedUrl> {
    let with_protocol = correct_protocol(giturl);
    parse_url(&with_protocol).or_else(|| parse_url(&correct_url(&with_protocol)))
}

/// The schemes hosted-git-info knows; anything else before the first colon
/// is not taken for a scheme.
const KNOWN_PROTOCOLS: [&str; 12] = [
    "git+ssh:",
    "ssh:",
    "git+https:",
    "git:",
    "http:",
    "https:",
    "git+http:",
    "github:",
    "bitbucket:",
    "gitlab:",
    "gist:",
    "sourcehut:",
];

/// Accept input like `git:github.com:user/repo` and insert the `//` after
/// the first colon.
fn correct_protocol(arg: &str) -> String {
    let first_colon = arg.find(':');
    let proto = first_colon.map_or("", |colon| &arg[..=colon]);
    if KNOWN_PROTOCOLS.contains(&proto) {
        return arg.to_owned();
    }
    if first_colon.is_some_and(|colon| arg[colon..].starts_with("://")) {
        // `<foo>://<bar>` is already a URL.
        return arg.to_owned();
    }
    if let Some(first_at) = arg.find('@') {
        return if first_colon.is_none_or(|colon| first_at > colon) {
            // `<foo>:<bar>@<baz>`: assume a git+ssh URL.
            format!("git+ssh://{arg}")
        } else {
            // `git@github.com:npm/hosted-git-info.git`
            arg.to_owned()
        };
    }
    // `<foo>:<bar>` becomes `<foo>://<bar>`.
    let split = first_colon.map_or(0, |colon| colon + 1);
    format!("{}//{}", &arg[..split], &arg[split..])
}

/// The last `needle` that comes before the first `#`.
fn last_index_before_hash(s: &str, needle: char) -> Option<usize> {
    match s.find('#') {
        Some(hash) => s[..hash].rfind(needle),
        None => s.rfind(needle),
    }
}

/// Try to make an scp-style URL parse: `user@host:path` has its last colon
/// (before any `#`) turned into a slash, and a URL with no protocol at all
/// gets `git+ssh://`.
fn correct_url(giturl: &str) -> String {
    // An `@` or `:` after the first hash belongs to the committish.
    let last_at = last_index_before_hash(giturl, '@');
    let last_colon = last_index_before_hash(giturl, ':');
    let mut giturl = giturl.to_owned();
    if let Some(colon) = last_colon
        && last_at.is_none_or(|at| colon > at)
    {
        // The last colon comes after the `@` (or there is none), as in
        // `proto://user@hostname.com:user/repo`: it starts the path.
        giturl.replace_range(colon..=colon, "/");
    }
    if last_index_before_hash(&giturl, ':').is_none() && !giturl.contains("//") {
        // No colon at all, as in `user@hostname.com/user/repo`.
        giturl = format!("git+ssh://{giturl}");
    }
    giturl
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(spec: &str) -> Option<GitHost> {
        from_url(spec).map(|hosted| hosted.host)
    }

    #[test]
    fn shorthand_and_shortcuts() {
        assert_eq!(host("user/repo"), Some(GitHost::Github));
        assert_eq!(host("user/repo#v1.2.3"), Some(GitHost::Github));
        assert_eq!(host("github:user/repo"), Some(GitHost::Github));
        assert_eq!(host("gitlab:group/sub/repo"), Some(GitHost::Gitlab));
        assert_eq!(host("gist:0123456789abcdef"), Some(GitHost::Gist));
        assert_eq!(host("./user/repo"), None);
        assert_eq!(host("/user/repo"), None);
        assert_eq!(host("user/repo/extra"), None);
        assert_eq!(host("@scope/name"), None);
        assert_eq!(host("user/repo/"), None);
    }

    #[test]
    fn urls_on_known_hosts() {
        assert_eq!(
            host("https://github.com/user/repo.git"),
            Some(GitHost::Github)
        );
        assert_eq!(host("git@github.com:user/repo.git"), Some(GitHost::Github));
        assert_eq!(
            host("git+ssh://git@bitbucket.org/user/repo"),
            Some(GitHost::Bitbucket)
        );
        assert_eq!(host("https://www.gitlab.com/a/b/c"), Some(GitHost::Gitlab));
        // Archive downloads are tarballs, not repositories.
        assert_eq!(host("https://github.com/user/repo/archive/v1.tar.gz"), None);
        assert_eq!(host("https://bitbucket.org/user/repo/get/v1.tar.gz"), None);
        assert_eq!(host("https://example.com/user/repo"), None);
        // bitbucket is not served over git://.
        assert_eq!(host("git://bitbucket.org/user/repo"), None);
    }

    #[test]
    fn the_committish_is_decoded() {
        let hosted = from_url("github:user/repo#semver:%5E1.2.3").expect("hosted");
        assert_eq!(hosted.committish.as_deref(), Some("semver:^1.2.3"));
        assert!(from_url("github:user/repo#%zz").is_none());
    }
}
