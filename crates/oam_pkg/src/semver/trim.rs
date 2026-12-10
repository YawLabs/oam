//! Joining an operator to its version: `> 1.2.3` becomes `>1.2.3`.
//!
//! node-semver used to do this with one global regular expression and now
//! does it with a hand-written scanner that reproduces that expression's
//! match boundaries in linear time (`internal/trim-comparator-whitespace.js`).
//! This is that scanner, function for function. It decides only where a
//! candidate version ends so scanning can resume after it; whether the text
//! is a valid range is decided later.

use super::js::is_js_whitespace;
use super::patterns::MAX_SAFE_BUILD_LENGTH;
use super::version::MAX_LENGTH;

struct Scanner<'a> {
    range: &'a [char],
}

impl Scanner<'_> {
    fn at(&self, index: usize) -> Option<char> {
        self.range.get(index).copied()
    }

    fn is_whitespace(&self, index: usize) -> bool {
        self.at(index).is_some_and(is_js_whitespace)
    }

    /// `v`, `=` or whitespace: the historical prefixes of a version.
    fn is_version_prefix(&self, index: usize) -> bool {
        matches!(self.at(index), Some('v' | '=')) || self.is_whitespace(index)
    }

    fn is_digit(&self, index: usize) -> bool {
        self.at(index).is_some_and(|c| c.is_ascii_digit())
    }

    fn is_letter(&self, index: usize) -> bool {
        self.at(index).is_some_and(|c| c.is_ascii_alphabetic())
    }

    fn is_identifier_character(&self, index: usize) -> bool {
        self.at(index)
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '-')
    }

    /// A digit or a wildcard: where a version component can begin.
    fn is_version_start(&self, index: usize) -> bool {
        self.is_digit(index) || matches!(self.at(index), Some('x' | 'X' | '*'))
    }

    /// The end of a run of digits, reading at most `limit` of them.
    fn digits_end(&self, start: usize, limit: usize) -> usize {
        // Upstream finds the whole run and then clamps; stopping at the
        // limit gives the same answer without rereading a long run.
        let mut end = start;
        while end - start < limit && self.is_digit(end) {
            end += 1;
        }
        end
    }

    /// Strict reads just the `0` of `012`; loose reads all of it.
    fn version_number_end(&self, start: usize, loose: bool) -> usize {
        if !loose && self.at(start) == Some('0') {
            return start + 1;
        }
        if !self.is_digit(start) {
            return start;
        }
        // Strict syntax allows a nonzero digit plus MAX_LENGTH more.
        self.digits_end(start, if loose { MAX_LENGTH } else { MAX_LENGTH + 1 })
    }

    fn prerelease_identifier_end(&self, start: usize, loose: bool) -> usize {
        let digits_end = self.digits_end(start, MAX_LENGTH);
        // The non-numeric form is tried before the numeric one.
        if self.is_letter(digits_end) || self.at(digits_end) == Some('-') {
            let mut end = digits_end + 1;
            let limit = end + MAX_SAFE_BUILD_LENGTH;
            while end < limit && self.is_identifier_character(end) {
                end += 1;
            }
            return end;
        }
        self.version_number_end(start, loose)
    }

    fn prerelease_end(&self, start: usize, loose: bool) -> usize {
        let hyphen = self.at(start) == Some('-');
        if !loose && !hyphen {
            return start;
        }
        let identifier_start = start + usize::from(hyphen);
        let mut end = self.prerelease_identifier_end(identifier_start, loose);
        if end == identifier_start {
            if !loose || !hyphen {
                return start;
            }
            // In loose syntax a lone hyphen can itself be the identifier.
            end = self.prerelease_identifier_end(start, loose);
        }
        while self.at(end) == Some('.') {
            let next = self.prerelease_identifier_end(end + 1, loose);
            if next == end + 1 {
                break;
            }
            end = next;
        }
        end
    }

    fn build_identifier_end(&self, start: usize) -> usize {
        let mut end = start;
        while end - start < MAX_SAFE_BUILD_LENGTH && self.is_identifier_character(end) {
            end += 1;
        }
        end
    }

    fn build_end(&self, start: usize) -> usize {
        if self.at(start) != Some('+') {
            return start;
        }
        let mut end = self.build_identifier_end(start + 1);
        if end == start + 1 {
            return start;
        }
        while self.at(end) == Some('.') {
            let next = self.build_identifier_end(end + 1);
            if next == end + 1 {
                break;
            }
            end = next;
        }
        end
    }

    /// Three loose numbers, then any prerelease and build suffix; `start`
    /// when there are not three.
    fn loose_full_version_end(&self, start: usize) -> usize {
        let mut end = start;
        for component in 0..3 {
            let next = self.version_number_end(end, true);
            if next == end {
                return start;
            }
            end = next;
            if component < 2 {
                if self.at(end) != Some('.') {
                    return start;
                }
                end += 1;
            }
        }
        self.build_end(self.prerelease_end(end, true))
    }

    fn partial_version_component_end(&self, start: usize) -> usize {
        if self.is_digit(start) {
            return self.version_number_end(start, false);
        }
        if self.is_version_start(start) {
            start + 1
        } else {
            start
        }
    }

    /// Up to three components (`1`, `1.2`, `1.x`), with strict suffixes
    /// after a third.
    fn partial_version_end(&self, start: usize) -> usize {
        let mut end = self.partial_version_component_end(start);
        for _ in 0..2 {
            if self.at(end) != Some('.') {
                return end;
            }
            let next = self.partial_version_component_end(end + 1);
            if next == end + 1 {
                return end;
            }
            end = next;
        }
        self.build_end(self.prerelease_end(end, false))
    }

    fn version_end(&self, start: usize) -> usize {
        let full = self.loose_full_version_end(start);
        if full != start {
            full
        } else {
            self.partial_version_end(start)
        }
    }

    /// The one whitespace character the replacement removes: the one right
    /// after the operator. Leading whitespace is kept.
    fn removable_whitespace(&self, match_start: usize) -> Option<usize> {
        let mut position = match_start;
        if self.is_whitespace(position) {
            position += 1;
        }
        if matches!(self.at(position), Some('<' | '>')) {
            position += 1;
        }
        if self.at(position) == Some('=') {
            position += 1;
        }
        self.is_whitespace(position).then_some(position)
    }
}

/// `> 1.2.3 < 2` becomes `>1.2.3 <2`; everything else is copied through.
pub(super) fn trim_comparator_whitespace(range: &str) -> String {
    let chars: Vec<char> = range.chars().collect();
    let scanner = Scanner { range: &chars };
    let mut result = String::with_capacity(range.len());
    let mut copy_from = 0;
    let mut cursor = 0;
    while cursor < chars.len() {
        let match_start = cursor;
        if matches!(chars[cursor], '<' | '>') {
            cursor += 1;
        } else if !scanner.is_version_prefix(cursor) && !scanner.is_version_start(cursor) {
            cursor += 1;
            continue;
        }
        // A v/=/whitespace run is consumed once, even when no version follows.
        while cursor < chars.len() && scanner.is_version_prefix(cursor) {
            cursor += 1;
        }
        if !scanner.is_version_start(cursor) {
            continue;
        }
        if let Some(position) = scanner.removable_whitespace(match_start) {
            if copy_from <= position {
                result.extend(&chars[copy_from..position]);
            }
            copy_from = position + 1;
        }
        // Skip the whole match, so the trailing `v` of a prerelease is not
        // taken for the prefix of another version.
        cursor = scanner.version_end(cursor);
    }
    result.extend(&chars[copy_from.min(chars.len())..]);
    result
}

#[cfg(test)]
mod tests {
    use super::trim_comparator_whitespace as trim;

    #[test]
    fn joins_operator_and_version() {
        assert_eq!(trim("> 1.2.3 < 2"), ">1.2.3 <2");
        assert_eq!(trim(">= 1.2.3"), ">=1.2.3");
        assert_eq!(trim("> invalid"), "> invalid");
        assert_eq!(trim(" > 1"), " >1");
        assert_eq!(trim("1.2.3 - 2.0.0"), "1.2.3 - 2.0.0");
        assert_eq!(trim("< x"), "<x");
        assert_eq!(trim("= 1.2.3"), "=1.2.3");
    }
}
