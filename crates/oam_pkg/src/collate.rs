//! The string order npm sorts keys with.
//!
//! npm does not sort in byte order. Every place it orders names -- the
//! `packages` map of a lockfile, the fields of an entry, a dependency map in
//! `package.json` -- goes through `a.localeCompare(b, 'en')`, which is ICU
//! collation for English. The two orders disagree on exactly the characters
//! package names are made of: byte order puts `Base64` before `base64` and
//! `is-number` before `is_number`; npm writes them the other way round. A
//! lockfile written in the wrong order still works, but every later `npm
//! install` rewrites it, and the diff is noise in someone's review.
//!
//! oam links no ICU, so this module owns the comparison -- for **printable
//! ASCII only** (U+0020 to U+007E), which covers every legal package name.
//! Within that range English collation reduces to two rules, and the fixture
//! `tests/fixtures/collation/en.json` (written by `Intl.Collator('en')`)
//! proves the reduction against the real thing:
//!
//! 1. Compare the strings character by character by *primary* rank, where
//!    punctuation comes first in a fixed order, then digits, then letters
//!    with upper and lower case ranked together. A string that is a prefix
//!    of another sorts first.
//! 2. Only if that finds no difference anywhere, the first position where
//!    the case differs decides: lowercase before uppercase.
//!
//! Anything outside the range -- a control character, a non-ASCII letter in
//! a workspace directory name -- has an order that depends on Unicode
//! collation data this crate does not carry. It is refused with
//! [`Unsortable`] rather than placed by a guess.
//!
//! A second, separate rule comes from JavaScript itself, not from collation:
//! an object lists keys that are array indices (`"0"`, `"7"`, `"42"`) first,
//! in numeric order, no matter how they were inserted. npm builds its sorted
//! maps as plain objects, so a dependency named `7` lands above one named
//! `10`, and both above everything else. [`array_index`] recognises them.

use std::cmp::Ordering;

/// A name whose position in npm's order this crate cannot prove.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "cannot place {name:?} in npm's sort order: character {character:?} is outside printable ASCII"
)]
pub struct Unsortable {
    /// The whole name.
    pub name: String,
    /// The first character that is out of range.
    pub character: char,
}

/// Printable ASCII that is neither a digit nor a letter, in the order English
/// collation ranks it (CLDR root). Digits follow, then letters.
const PUNCTUATION: &[u8] = b" _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";

/// The primary rank of a printable ASCII byte: punctuation, then digits,
/// then letters with both cases sharing a rank.
fn primary(byte: u8) -> Option<u8> {
    let punctuation = PUNCTUATION.len() as u8;
    match byte {
        b'0'..=b'9' => Some(punctuation + (byte - b'0')),
        b'a'..=b'z' => Some(punctuation + 10 + (byte - b'a')),
        b'A'..=b'Z' => Some(punctuation + 10 + (byte - b'A')),
        _ => PUNCTUATION
            .iter()
            .position(|p| *p == byte)
            .map(|index| index as u8),
    }
}

/// A precomputed sort key: comparing two keys with `Ord` is comparing their
/// strings the way `localeCompare(_, 'en')` does.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct EnKey {
    // Field order is the comparison: all primary ranks first, case last.
    primary: Vec<u8>,
    upper: Vec<bool>,
}

/// The sort key of `name`, or [`Unsortable`] when it holds a character
/// outside printable ASCII.
pub fn en_key(name: &str) -> Result<EnKey, Unsortable> {
    let mut primary_ranks = Vec::with_capacity(name.len());
    let mut upper = Vec::with_capacity(name.len());
    for character in name.chars() {
        let rank = u8::try_from(character).ok().and_then(primary);
        let Some(rank) = rank else {
            return Err(Unsortable {
                name: name.to_string(),
                character,
            });
        };
        primary_ranks.push(rank);
        upper.push(character.is_ascii_uppercase());
    }
    Ok(EnKey {
        primary: primary_ranks,
        upper,
    })
}

/// `a.localeCompare(b, 'en')` for printable ASCII.
pub fn compare_en(a: &str, b: &str) -> Result<Ordering, Unsortable> {
    Ok(en_key(a)?.cmp(&en_key(b)?))
}

/// The numeric value of a key JavaScript treats as an array index: a
/// canonical decimal integer (no sign, no leading zero) below 2^32 - 1. An
/// object enumerates such keys first, in numeric order.
pub fn array_index(key: &str) -> Option<u32> {
    let canonical = key == "0" || (!key.starts_with('0') && !key.is_empty());
    if !canonical || !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    key.parse::<u32>().ok().filter(|n| *n < u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_printable_ascii_byte_has_a_rank_and_nothing_else_does() {
        let mut ranks = std::collections::BTreeSet::new();
        for byte in 0u8..=255 {
            match primary(byte) {
                Some(rank) => {
                    assert!((0x20..=0x7e).contains(&byte), "{byte:#x}");
                    ranks.insert(rank);
                }
                None => assert!(!(0x20..=0x7e).contains(&byte), "{byte:#x}"),
            }
        }
        // 95 printable characters, 26 of which share a rank with their
        // other case.
        assert_eq!(ranks.len(), 95 - 26);
    }

    #[test]
    fn the_cases_byte_order_gets_wrong() {
        let less = |a: &str, b: &str| {
            assert_eq!(compare_en(a, b), Ok(Ordering::Less), "{a:?} < {b:?}");
            assert_eq!(compare_en(b, a), Ok(Ordering::Greater), "{b:?} > {a:?}");
        };
        less("base64", "Base64");
        less("is_number", "is-number");
        less("is-number", "is.number");
        less("jsonparse", "JSONStream");
        less(
            "node_modules/debug-log",
            "node_modules/debug/node_modules/ms",
        );
        less("node_modules/@types/q", "node_modules/2-thenable");
        less("a", "a-b");
        less("", "a");
        // Case only breaks a tie; a later letter difference wins over an
        // earlier case difference.
        less("Ab", "ac");
        less("aB", "Ab");
        assert_eq!(compare_en("same", "same"), Ok(Ordering::Equal));
    }

    #[test]
    fn out_of_range_names_are_refused() {
        for (name, bad) in [
            ("café", 'é'),
            ("a\tb", '\t'),
            ("x\u{7f}", '\u{7f}'),
            ("日本", '日'),
        ] {
            let err = en_key(name).unwrap_err();
            assert_eq!(err.character, bad);
            assert_eq!(err.name, name);
            assert!(compare_en("a", name).is_err());
            assert!(compare_en(name, "a").is_err());
        }
        assert_eq!(
            en_key("café").unwrap_err().to_string(),
            "cannot place \"café\" in npm's sort order: character 'é' is outside printable ASCII"
        );
    }

    #[test]
    fn array_indices_are_canonical_integers_only() {
        assert_eq!(array_index("0"), Some(0));
        assert_eq!(array_index("7"), Some(7));
        assert_eq!(array_index("4294967294"), Some(4_294_967_294));
        for not_an_index in [
            "",
            "00",
            "07",
            "-1",
            "+1",
            "1.0",
            "1e3",
            " 1",
            "7zip",
            "4294967295",
            "99999999999",
        ] {
            assert_eq!(array_index(not_an_index), None, "{not_an_index:?}");
        }
    }
}
