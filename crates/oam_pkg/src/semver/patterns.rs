//! node-semver's token table (`internal/re.js`), as compiled patterns.
//!
//! Each function below is one named token of that table and is built from
//! the same smaller tokens, so the two can be read side by side. These are
//! the "safe" forms node-semver itself matches with: `\s*` is at most one
//! whitespace character (input is whitespace-collapsed first), a run of
//! digits is at most [`MAX_LENGTH`] long and a run of identifier characters
//! at most [`MAX_SAFE_BUILD_LENGTH`]. The one exception is the build-metadata
//! stripper, which upstream builds from the unbounded source on purpose.

use std::sync::OnceLock;

use super::js::is_js_whitespace;
use super::re::{Class, Node, Pattern, UNBOUNDED, alt, cap, lit, opt, seq, star, text};
use super::version::MAX_LENGTH;

/// Longest run of identifier characters a safe pattern accepts: the length
/// limit less the shortest version that can carry one, `0.0.0+`.
pub(super) const MAX_SAFE_BUILD_LENGTH: usize = MAX_LENGTH - 6;

fn digit(c: char) -> bool {
    c.is_ascii_digit()
}

fn nonzero_digit(c: char) -> bool {
    matches!(c, '1'..='9')
}

/// `[a-zA-Z-]`
fn letter_dash(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '-'
}

/// `[a-zA-Z0-9-]`
fn letter_dash_number(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-'
}

/// `[v=\s]`
fn v_eq_space(c: char) -> bool {
    c == 'v' || c == '=' || is_js_whitespace(c)
}

const SPACE: Class = is_js_whitespace;

/// `\s*` in a safe pattern.
fn space_opt() -> Node {
    Node::Rep(SPACE, 0, 1)
}

/// `\s+` in a safe pattern.
fn space_one() -> Node {
    Node::Rep(SPACE, 1, 1)
}

/// `0|[1-9]\d*`
fn numeric_identifier() -> Node {
    alt(vec![
        lit('0'),
        seq(vec![
            Node::Set(nonzero_digit),
            Node::Rep(digit, 0, MAX_LENGTH),
        ]),
    ])
}

/// `\d+`
fn numeric_identifier_loose() -> Node {
    Node::Rep(digit, 1, MAX_LENGTH)
}

/// `\d*[a-zA-Z-][a-zA-Z0-9-]*`
fn non_numeric_identifier() -> Node {
    seq(vec![
        Node::Rep(digit, 0, MAX_LENGTH),
        Node::Set(letter_dash),
        Node::Rep(letter_dash_number, 0, MAX_SAFE_BUILD_LENGTH),
    ])
}

/// `(N)\.(N)\.(N)`
fn main_version(loose: bool) -> Node {
    let n = || {
        if loose {
            numeric_identifier_loose()
        } else {
            numeric_identifier()
        }
    };
    seq(vec![cap(n()), lit('.'), cap(n()), lit('.'), cap(n())])
}

/// A non-numeric identifier or a numeric one, in that order: the non-numeric
/// form also covers digits followed by a letter, so it has to be tried first.
fn prerelease_identifier(loose: bool) -> Node {
    alt(vec![
        non_numeric_identifier(),
        if loose {
            numeric_identifier_loose()
        } else {
            numeric_identifier()
        },
    ])
}

/// `(?:-(ID(?:\.ID)*))`, the hyphen optional when loose.
fn prerelease(loose: bool) -> Node {
    let ids = cap(seq(vec![
        prerelease_identifier(loose),
        star(seq(vec![lit('.'), prerelease_identifier(loose)])),
    ]));
    if loose {
        seq(vec![opt(lit('-')), ids])
    } else {
        seq(vec![lit('-'), ids])
    }
}

/// `(?:\+([a-zA-Z0-9-]+(?:\.[a-zA-Z0-9-]+)*))`
fn build(max: usize) -> Node {
    let id = || Node::Rep(letter_dash_number, 1, max);
    seq(vec![
        lit('+'),
        cap(seq(vec![id(), star(seq(vec![lit('.'), id()]))])),
    ])
}

/// `v?MAIN PRERELEASE? BUILD?`
fn full_plain() -> Node {
    seq(vec![
        opt(lit('v')),
        main_version(false),
        opt(prerelease(false)),
        opt(build(MAX_SAFE_BUILD_LENGTH)),
    ])
}

/// `[v=\s]*MAINLOOSE PRERELEASELOOSE? BUILD?`
fn loose_plain() -> Node {
    seq(vec![
        Node::Rep(v_eq_space, 0, UNBOUNDED),
        main_version(true),
        opt(prerelease(true)),
        opt(build(MAX_SAFE_BUILD_LENGTH)),
    ])
}

/// `((?:<|>)?=?)`
fn gtlt() -> Node {
    cap(seq(vec![opt(alt(vec![lit('<'), lit('>')])), opt(lit('='))]))
}

/// A numeric identifier, `x`, `X` or `*`.
fn xrange_identifier(loose: bool) -> Node {
    alt(vec![
        if loose {
            numeric_identifier_loose()
        } else {
            numeric_identifier()
        },
        lit('x'),
        lit('X'),
        lit('*'),
    ])
}

/// `[v=\s]*(X)(?:\.(X)(?:\.(X)(?:PRERELEASE)?BUILD?)?)?`
fn xrange_plain(loose: bool) -> Node {
    seq(vec![
        Node::Rep(v_eq_space, 0, UNBOUNDED),
        cap(xrange_identifier(loose)),
        opt(seq(vec![
            lit('.'),
            cap(xrange_identifier(loose)),
            opt(seq(vec![
                lit('.'),
                cap(xrange_identifier(loose)),
                opt(prerelease(loose)),
                opt(build(MAX_SAFE_BUILD_LENGTH)),
            ])),
        ])),
    ])
}

/// `(?:~>?)`
fn lone_tilde() -> Node {
    seq(vec![lit('~'), opt(lit('>'))])
}

/// Every pattern the semver module matches with.
pub(super) struct Patterns {
    /// `^FULLPLAIN$`. Groups: major, minor, patch, prerelease, build.
    pub(super) full: Pattern,
    /// `^LOOSEPLAIN$`. Same groups.
    pub(super) loose: Pattern,
    /// `^GTLT\s*XRANGEPLAIN$`. Groups: operator, M, m, p, prerelease, build.
    pub(super) xrange: Pattern,
    pub(super) xrange_loose: Pattern,
    /// `(\s*)~>?\s+`, global.
    pub(super) tilde_trim: Pattern,
    /// `^~>?XRANGEPLAIN$`. Groups: M, m, p, prerelease, build.
    pub(super) tilde: Pattern,
    pub(super) tilde_loose: Pattern,
    /// `(\s*)\^\s+`, global.
    pub(super) caret_trim: Pattern,
    /// `^\^XRANGEPLAIN$`. Groups: M, m, p, prerelease, build.
    pub(super) caret: Pattern,
    pub(super) caret_loose: Pattern,
    /// `^GTLT\s*(FULLPLAIN)$|^$`. Groups: operator, version text.
    pub(super) comparator: Pattern,
    pub(super) comparator_loose: Pattern,
    /// `^\s*(XRANGEPLAIN)\s+-\s+(XRANGEPLAIN)\s*$`. Groups: from, its M, m,
    /// p, prerelease, build (1-6), then to and the same five (7-12).
    pub(super) hyphen_range: Pattern,
    pub(super) hyphen_range_loose: Pattern,
    /// `(<|>)?=?\s*\*`
    pub(super) star: Pattern,
    /// `^\s*>=\s*0\.0\.0\s*$`
    pub(super) gte0: Pattern,
    /// `^\s*>=\s*0\.0\.0-0\s*$`
    pub(super) gte0_pre: Pattern,
    /// Safe build metadata, for the per-comparator strip.
    pub(super) build: Pattern,
    /// Unbounded build metadata, for the whole-range strip.
    pub(super) build_unbounded: Pattern,
}

pub(super) fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let anchored = |body: Vec<Node>| {
            let mut nodes = vec![Node::Start];
            nodes.extend(body);
            nodes.push(Node::End);
            Pattern::new(seq(nodes))
        };
        let comparator = |plain: Node| {
            Pattern::new(alt(vec![
                seq(vec![
                    Node::Start,
                    gtlt(),
                    space_opt(),
                    cap(plain),
                    Node::End,
                ]),
                seq(vec![Node::Start, Node::End]),
            ]))
        };
        let hyphen = |loose: bool| {
            anchored(vec![
                space_opt(),
                cap(xrange_plain(loose)),
                space_one(),
                lit('-'),
                space_one(),
                cap(xrange_plain(loose)),
                space_opt(),
            ])
        };
        let gte0 = |version: &str| {
            anchored(vec![
                space_opt(),
                text(">="),
                space_opt(),
                text(version),
                space_opt(),
            ])
        };
        Patterns {
            full: anchored(vec![full_plain()]),
            loose: anchored(vec![loose_plain()]),
            xrange: anchored(vec![gtlt(), space_opt(), xrange_plain(false)]),
            xrange_loose: anchored(vec![gtlt(), space_opt(), xrange_plain(true)]),
            tilde_trim: Pattern::new(seq(vec![cap(space_opt()), lone_tilde(), space_one()])),
            tilde: anchored(vec![lone_tilde(), xrange_plain(false)]),
            tilde_loose: anchored(vec![lone_tilde(), xrange_plain(true)]),
            caret_trim: Pattern::new(seq(vec![cap(space_opt()), lit('^'), space_one()])),
            caret: anchored(vec![lit('^'), xrange_plain(false)]),
            caret_loose: anchored(vec![lit('^'), xrange_plain(true)]),
            comparator: comparator(full_plain()),
            comparator_loose: comparator(loose_plain()),
            hyphen_range: hyphen(false),
            hyphen_range_loose: hyphen(true),
            star: Pattern::new(seq(vec![
                opt(cap(alt(vec![lit('<'), lit('>')]))),
                opt(lit('=')),
                space_opt(),
                lit('*'),
            ])),
            gte0: gte0("0.0.0"),
            gte0_pre: gte0("0.0.0-0"),
            build: Pattern::new(build(MAX_SAFE_BUILD_LENGTH)),
            build_unbounded: Pattern::new(build(UNBOUNDED)),
        }
    })
}
