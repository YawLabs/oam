//! The few JavaScript string and number behaviours node-semver's results
//! depend on, reproduced exactly: what counts as whitespace, how `trim` and
//! `split(/\s+/)` treat the edges of a string, and how a number prints.

/// Whether `c` is matched by `\s` in a JavaScript regular expression (and so
/// stripped by `String.prototype.trim`). Not `char::is_whitespace`: U+FEFF
/// is whitespace here and U+0085 is not.
pub(crate) fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{000B}'
            | '\u{000C}'
            | '\r'
            | ' '
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

/// `String.prototype.trim`.
pub(crate) fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// `s.split(/\s+/)`: unlike `str::split_whitespace`, whitespace at either
/// end yields an empty first or last piece, and the empty string yields one
/// empty piece.
pub(crate) fn js_split_whitespace(s: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut piece_start = 0;
    let mut chars = s.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if !is_js_whitespace(c) {
            continue;
        }
        pieces.push(&s[piece_start..index]);
        let mut end = index + c.len_utf8();
        while let Some((next_index, next)) = chars.peek().copied() {
            if !is_js_whitespace(next) {
                break;
            }
            end = next_index + next.len_utf8();
            chars.next();
        }
        piece_start = end;
    }
    pieces.push(&s[piece_start..]);
    pieces
}

/// `s.trim().replace(/\s+/g, ' ')`.
pub(crate) fn js_collapse_whitespace(s: &str) -> String {
    let trimmed = js_trim(s);
    let mut out = String::with_capacity(trimmed.len());
    let mut in_space = false;
    for c in trimmed.chars() {
        if is_js_whitespace(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    out
}

/// The length of a string as JavaScript counts it: UTF-16 code units.
pub(crate) fn js_length(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// `${+digits + 1}`: a run of ASCII digits read as a JavaScript number,
/// incremented and printed back.
///
/// node-semver computes the upper bound of `^1.2.3`, `1.x` and the like this
/// way, in double arithmetic. The printed text matters past the point where
/// doubles stop being exact: up to 2^53 the answer is the exact successor;
/// beyond it the sum is rounded, and from 1e21 it prints in exponent form
/// (`1e+21`), which no version pattern accepts.
pub(crate) fn js_increment(digits: &str) -> String {
    let significant = digits.trim_start_matches('0');
    if significant.len() <= 15 {
        // At most 15 digits: below 2^53, exact in a u64 and in a double.
        let value: u64 = significant.parse().unwrap_or(0);
        return (value + 1).to_string();
    }
    // Rust and JavaScript both read a decimal string as the nearest double
    // and both print the shortest digits that read back to the same double.
    let value: f64 = significant.parse().unwrap_or(f64::INFINITY);
    let sum = value + 1.0;
    if sum < 1e21 {
        format!("{sum}")
    } else if sum.is_finite() {
        format!("{sum:e}").replace('e', "e+")
    } else {
        "Infinity".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_whitespace_keeps_empty_edges() {
        assert_eq!(js_split_whitespace(""), vec![""]);
        assert_eq!(js_split_whitespace("a"), vec!["a"]);
        assert_eq!(js_split_whitespace(" a"), vec!["", "a"]);
        assert_eq!(js_split_whitespace("a "), vec!["a", ""]);
        assert_eq!(js_split_whitespace("a \t b"), vec!["a", "b"]);
        assert_eq!(js_split_whitespace(" "), vec!["", ""]);
    }

    #[test]
    fn whitespace_is_javascripts_not_rusts() {
        assert!(is_js_whitespace('\u{FEFF}'));
        assert!(!is_js_whitespace('\u{0085}'));
        assert_eq!(js_trim("\u{FEFF} 1.2.3\u{00A0}"), "1.2.3");
        assert_eq!(js_collapse_whitespace("  a \t\n b  "), "a b");
    }

    #[test]
    fn increment_prints_as_a_javascript_number() {
        assert_eq!(js_increment("0"), "1");
        assert_eq!(js_increment("007"), "8");
        assert_eq!(js_increment("9007199254740991"), "9007199254740992");
        // 2^53 + 1 is not representable: the sum rounds back down.
        assert_eq!(js_increment("9007199254740992"), "9007199254740992");
        assert_eq!(js_increment("99999999999999999999"), "100000000000000000000");
        assert_eq!(js_increment("999999999999999999999"), "1e+21");
        assert_eq!(js_increment("1234500000000000000000000"), "1.2345e+24");
    }

    #[test]
    fn length_counts_utf16_units() {
        assert_eq!(js_length("abc"), 3);
        assert_eq!(js_length("\u{1F600}"), 2);
    }
}
