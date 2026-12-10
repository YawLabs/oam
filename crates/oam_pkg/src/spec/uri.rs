//! The URL pieces npm's spec classification is written in terms of:
//! `encodeURIComponent`, `decodeURIComponent` and the fields of `new URL()`.

use url::Url;

/// Whether `encodeURIComponent(s) === s`: every character is one that
/// function leaves alone (ASCII letters and digits and `-_.!~*'()`).
pub(super) fn is_uri_component(s: &str) -> bool {
    s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
    })
}

/// `decodeURIComponent`: `None` where JavaScript throws `URIError` (a `%`
/// not followed by two hex digits, or escapes that are not UTF-8).
pub(super) fn decode_uri_component(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex_value(*bytes.get(index + 1)?)?;
            let low = hex_value(*bytes.get(index + 2)?)?;
            out.push(high * 16 + low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    // A literal character is always a complete UTF-8 sequence, so escaped
    // bytes can only form a character with other escaped bytes; validating
    // the whole buffer is the same as validating each escaped run.
    String::from_utf8(out).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// The fields of a parsed URL, named and shaped as on JavaScript's `URL`.
pub(super) struct ParsedUrl {
    /// The scheme, lowercased, with its trailing `:`.
    pub(super) protocol: String,
    /// The host without port; empty when the URL has none.
    pub(super) hostname: String,
    pub(super) pathname: String,
    /// The fragment with its leading `#`, or empty when there is none or it
    /// is empty.
    pub(super) hash: String,
}

/// `new URL(text)`, or `None` where it throws.
pub(super) fn parse_url(text: &str) -> Option<ParsedUrl> {
    let url = Url::parse(text).ok()?;
    Some(ParsedUrl {
        protocol: format!("{}:", url.scheme()),
        hostname: url.host_str().unwrap_or("").to_owned(),
        pathname: url.path().to_owned(),
        hash: match url.fragment() {
            Some(fragment) if !fragment.is_empty() => format!("#{fragment}"),
            _ => String::new(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoding_fails_where_javascript_throws() {
        assert_eq!(decode_uri_component("a%20b").as_deref(), Some("a b"));
        assert_eq!(
            decode_uri_component("%E2%9C%93").as_deref(),
            Some("\u{2713}")
        );
        assert_eq!(decode_uri_component("%"), None);
        assert_eq!(decode_uri_component("%zz"), None);
        assert_eq!(decode_uri_component("%E2%9C"), None);
        assert_eq!(decode_uri_component("%C0%80"), None);
    }

    #[test]
    fn url_fields() {
        let url = parse_url("git+ssh://git@example.com/a/b.git#v1").expect("parses");
        assert_eq!(url.protocol, "git+ssh:");
        assert_eq!(url.hostname, "example.com");
        assert_eq!(url.pathname, "/a/b.git");
        assert_eq!(url.hash, "#v1");
        let shortcut = parse_url("github:user/repo").expect("parses");
        assert_eq!(shortcut.hostname, "");
        assert_eq!(shortcut.pathname, "user/repo");
        assert!(parse_url("git+ssh://git@example.com:user/repo").is_none());
        assert!(parse_url("no scheme").is_none());
    }
}
