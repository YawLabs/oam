//! A small backtracking matcher for the handful of patterns node-semver is
//! defined by.
//!
//! node-semver does not have a grammar: a range is rewritten by a pipeline of
//! regular-expression replacements, and what a given input means is whatever
//! that pipeline does with it, backtracking included (`1.2.3-` is a valid
//! loose version only because an optional hyphen gives its character back).
//! Re-deriving each pattern as a hand-written scanner would mean re-deriving
//! those accidents one at a time. This module instead runs the same patterns
//! on the same kind of engine V8 uses for them: ordered alternation, greedy
//! quantifiers, backtracking, capture groups.
//!
//! It is deliberately not a general regex engine. Patterns are built from
//! Rust combinators, not parsed from text; the only quantified things are a
//! single character class (bounded or not), an optional group and a starred
//! group whose body always consumes input. The matcher keeps its own
//! backtrack stack, so a megabyte of input costs heap, never call depth.

/// A character class: one predicate over one character.
pub(super) type Class = fn(char) -> bool;

/// No upper bound on a class repetition.
pub(super) const UNBOUNDED: usize = usize::MAX;

/// A pattern under construction.
pub(super) enum Node {
    /// One literal character.
    Lit(char),
    /// One character of a class.
    Set(Class),
    /// Between `min` and `max` characters of a class, as many as possible.
    Rep(Class, usize, usize),
    /// Each node in turn.
    Seq(Vec<Node>),
    /// The first alternative that lets the rest of the pattern match.
    Alt(Vec<Node>),
    /// The node, or nothing; the node is tried first.
    Opt(Box<Node>),
    /// The node any number of times, as many as possible. The node must
    /// consume at least one character whenever it matches.
    Star(Box<Node>),
    /// A capture group. Groups are numbered from 1 in the order they open,
    /// as in JavaScript.
    Cap(Box<Node>),
    /// Start of input (`^`).
    Start,
    /// End of input (`$`, without the multiline flag).
    End,
}

pub(super) fn lit(c: char) -> Node {
    Node::Lit(c)
}

/// The characters of `s`, one after another.
pub(super) fn text(s: &str) -> Node {
    Node::Seq(s.chars().map(Node::Lit).collect())
}

pub(super) fn seq(nodes: Vec<Node>) -> Node {
    Node::Seq(nodes)
}

pub(super) fn alt(nodes: Vec<Node>) -> Node {
    Node::Alt(nodes)
}

pub(super) fn opt(node: Node) -> Node {
    Node::Opt(Box::new(node))
}

pub(super) fn star(node: Node) -> Node {
    Node::Star(Box::new(node))
}

pub(super) fn cap(node: Node) -> Node {
    Node::Cap(Box::new(node))
}

#[derive(Clone, Copy)]
enum Inst {
    Char(char),
    Set(Class),
    Rep(Class, usize, usize),
    /// Continue at the next instruction; on failure resume at the target.
    Split(usize),
    Jmp(usize),
    /// Record the current position in a capture slot.
    Save(usize),
    Start,
    End,
    Match,
}

/// What the matcher can fall back to.
enum Frame {
    /// Resume at `pc` with the input at `pos`.
    Goto { pc: usize, pos: usize },
    /// A class repetition that took `count` characters from `start` and may
    /// still give some back, down to `min`.
    Rep {
        pc: usize,
        start: usize,
        count: usize,
        min: usize,
    },
    /// Undo a capture slot write.
    Restore { slot: usize, old: usize },
}

const UNSET: usize = usize::MAX;

/// A compiled pattern.
pub(super) struct Pattern {
    prog: Vec<Inst>,
    slots: usize,
}

/// One successful match: where it starts and ends, and each group's span.
/// Positions index the `&[char]` the pattern ran over.
pub(super) struct Found {
    slots: Vec<usize>,
}

impl Found {
    pub(super) fn start(&self) -> usize {
        self.slots[0]
    }

    pub(super) fn end(&self) -> usize {
        self.slots[1]
    }

    /// The text of group `index` (1-based), or `None` when the group took no
    /// part in the match -- JavaScript's `undefined`.
    pub(super) fn group(&self, input: &[char], index: usize) -> Option<String> {
        let start = *self.slots.get(index * 2)?;
        let end = *self.slots.get(index * 2 + 1)?;
        if start == UNSET || end == UNSET {
            return None;
        }
        Some(input[start..end].iter().collect())
    }
}

impl Pattern {
    pub(super) fn new(node: Node) -> Self {
        let mut prog = Vec::new();
        // Group 0 is the whole match.
        let mut groups = 1;
        prog.push(Inst::Save(0));
        compile(&node, &mut prog, &mut groups);
        prog.push(Inst::Save(1));
        prog.push(Inst::Match);
        Pattern {
            prog,
            slots: groups * 2,
        }
    }

    /// Match starting exactly at `start`.
    pub(super) fn match_at(&self, input: &[char], start: usize) -> Option<Found> {
        let mut slots = vec![UNSET; self.slots];
        let mut frames: Vec<Frame> = Vec::new();
        let mut pc = 0;
        let mut pos = start;
        loop {
            let advanced = match self.prog[pc] {
                Inst::Char(c) => {
                    if input.get(pos) == Some(&c) {
                        pos += 1;
                        pc += 1;
                        true
                    } else {
                        false
                    }
                }
                Inst::Set(class) => {
                    if input.get(pos).is_some_and(|c| class(*c)) {
                        pos += 1;
                        pc += 1;
                        true
                    } else {
                        false
                    }
                }
                Inst::Rep(class, min, max) => {
                    let mut count = 0;
                    while count < max && input.get(pos + count).is_some_and(|c| class(*c)) {
                        count += 1;
                    }
                    if count < min {
                        false
                    } else {
                        if count > min {
                            frames.push(Frame::Rep {
                                pc: pc + 1,
                                start: pos,
                                count,
                                min,
                            });
                        }
                        pos += count;
                        pc += 1;
                        true
                    }
                }
                Inst::Split(other) => {
                    frames.push(Frame::Goto { pc: other, pos });
                    pc += 1;
                    true
                }
                Inst::Jmp(target) => {
                    pc = target;
                    true
                }
                Inst::Save(slot) => {
                    frames.push(Frame::Restore {
                        slot,
                        old: slots[slot],
                    });
                    slots[slot] = pos;
                    pc += 1;
                    true
                }
                Inst::Start => {
                    if pos == 0 {
                        pc += 1;
                        true
                    } else {
                        false
                    }
                }
                Inst::End => {
                    if pos == input.len() {
                        pc += 1;
                        true
                    } else {
                        false
                    }
                }
                Inst::Match => return Some(Found { slots }),
            };
            if advanced {
                continue;
            }
            // Backtrack to the most recent choice that has something left.
            loop {
                match frames.pop() {
                    None => return None,
                    Some(Frame::Restore { slot, old }) => slots[slot] = old,
                    Some(Frame::Goto { pc: to, pos: at }) => {
                        pc = to;
                        pos = at;
                        break;
                    }
                    Some(Frame::Rep {
                        pc: to,
                        start,
                        count,
                        min,
                    }) => {
                        let count = count - 1;
                        if count > min {
                            frames.push(Frame::Rep {
                                pc: to,
                                start,
                                count,
                                min,
                            });
                        }
                        pc = to;
                        pos = start + count;
                        break;
                    }
                }
            }
        }
    }

    /// The leftmost match starting at or after `from`.
    pub(super) fn find(&self, input: &[char], from: usize) -> Option<Found> {
        (from..=input.len()).find_map(|start| self.match_at(input, start))
    }

    /// Whether the pattern matches from the first character. Every pattern
    /// this is used with is anchored with [`Node::Start`].
    pub(super) fn matches(&self, s: &str) -> bool {
        let input: Vec<char> = s.chars().collect();
        self.match_at(&input, 0).is_some()
    }

    /// `String.prototype.replace` with a global pattern: every match, left to
    /// right, none overlapping, is replaced by what `replacement` returns.
    pub(super) fn replace_all(
        &self,
        s: &str,
        mut replacement: impl FnMut(&[char], &Found) -> String,
    ) -> String {
        let input: Vec<char> = s.chars().collect();
        let mut out = String::with_capacity(s.len());
        let mut copied = 0;
        let mut from = 0;
        while from <= input.len() {
            let Some(found) = self.find(&input, from) else {
                break;
            };
            out.extend(&input[copied..found.start()]);
            out.push_str(&replacement(&input, &found));
            copied = found.end();
            // An empty match must not be found again at the same place.
            from = if found.end() == found.start() {
                found.end() + 1
            } else {
                found.end()
            };
        }
        out.extend(&input[copied.min(input.len())..]);
        out
    }

    /// `String.prototype.replace` with a non-global pattern: only the
    /// leftmost match is replaced.
    pub(super) fn replace_first(
        &self,
        s: &str,
        replacement: impl FnOnce(&[char], &Found) -> String,
    ) -> String {
        let input: Vec<char> = s.chars().collect();
        let Some(found) = self.find(&input, 0) else {
            return s.to_owned();
        };
        let mut out = String::with_capacity(s.len());
        out.extend(&input[..found.start()]);
        out.push_str(&replacement(&input, &found));
        out.extend(&input[found.end()..]);
        out
    }
}

fn compile(node: &Node, prog: &mut Vec<Inst>, groups: &mut usize) {
    match node {
        Node::Lit(c) => prog.push(Inst::Char(*c)),
        Node::Set(class) => prog.push(Inst::Set(*class)),
        Node::Rep(class, min, max) => prog.push(Inst::Rep(*class, *min, *max)),
        Node::Seq(nodes) => {
            for node in nodes {
                compile(node, prog, groups);
            }
        }
        Node::Alt(nodes) => {
            let mut exits = Vec::new();
            for (index, node) in nodes.iter().enumerate() {
                if index + 1 < nodes.len() {
                    let split = prog.len();
                    prog.push(Inst::Split(0));
                    compile(node, prog, groups);
                    exits.push(prog.len());
                    prog.push(Inst::Jmp(0));
                    prog[split] = Inst::Split(prog.len());
                } else {
                    compile(node, prog, groups);
                }
            }
            let end = prog.len();
            for exit in exits {
                prog[exit] = Inst::Jmp(end);
            }
        }
        Node::Opt(node) => {
            let split = prog.len();
            prog.push(Inst::Split(0));
            compile(node, prog, groups);
            prog[split] = Inst::Split(prog.len());
        }
        Node::Star(node) => {
            let split = prog.len();
            prog.push(Inst::Split(0));
            compile(node, prog, groups);
            prog.push(Inst::Jmp(split));
            prog[split] = Inst::Split(prog.len());
        }
        Node::Cap(node) => {
            let group = *groups;
            *groups += 1;
            prog.push(Inst::Save(group * 2));
            compile(node, prog, groups);
            prog.push(Inst::Save(group * 2 + 1));
        }
        Node::Start => prog.push(Inst::Start),
        Node::End => prog.push(Inst::End),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digit(c: char) -> bool {
        c.is_ascii_digit()
    }

    fn chars(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    #[test]
    fn an_optional_gives_its_character_back() {
        // ^-?(-|\d+)$ : on "-" the optional hyphen must be returned.
        let p = Pattern::new(seq(vec![
            Node::Start,
            opt(lit('-')),
            cap(alt(vec![lit('-'), Node::Rep(digit, 1, UNBOUNDED)])),
            Node::End,
        ]));
        let input = chars("-");
        let found = p.match_at(&input, 0).expect("matches");
        assert_eq!(found.group(&input, 1).as_deref(), Some("-"));
        let input = chars("-12");
        let found = p.match_at(&input, 0).expect("matches");
        assert_eq!(found.group(&input, 1).as_deref(), Some("12"));
    }

    #[test]
    fn a_bounded_repetition_backs_off_one_at_a_time() {
        // ^(\d{1,3})(\d+)$
        let p = Pattern::new(seq(vec![
            Node::Start,
            cap(Node::Rep(digit, 1, 3)),
            cap(Node::Rep(digit, 1, UNBOUNDED)),
            Node::End,
        ]));
        let input = chars("12345");
        let found = p.match_at(&input, 0).expect("matches");
        assert_eq!(found.group(&input, 1).as_deref(), Some("123"));
        assert_eq!(found.group(&input, 2).as_deref(), Some("45"));
        let input = chars("12");
        let found = p.match_at(&input, 0).expect("matches");
        assert_eq!(found.group(&input, 1).as_deref(), Some("1"));
        assert_eq!(found.group(&input, 2).as_deref(), Some("2"));
        assert!(p.match_at(&chars("1"), 0).is_none());
    }

    #[test]
    fn alternation_is_ordered_and_groups_reset_on_backtrack() {
        // ^(?:(a)b|a(c))$
        let p = Pattern::new(seq(vec![
            Node::Start,
            alt(vec![
                seq(vec![cap(lit('a')), lit('b')]),
                seq(vec![lit('a'), cap(lit('c'))]),
            ]),
            Node::End,
        ]));
        let input = chars("ac");
        let found = p.match_at(&input, 0).expect("matches");
        assert_eq!(found.group(&input, 1), None);
        assert_eq!(found.group(&input, 2).as_deref(), Some("c"));
    }

    #[test]
    fn global_replace_visits_every_match_once() {
        // (\d)x -> <$1>
        let p = Pattern::new(seq(vec![cap(Node::Set(digit)), lit('x')]));
        let out = p.replace_all("1x2x 3 4x", |input, found| {
            format!("<{}>", found.group(input, 1).unwrap_or_default())
        });
        assert_eq!(out, "<1><2> 3 <4>");
        let out = p.replace_first("1x2x", |_, _| String::new());
        assert_eq!(out, "2x");
    }

    #[test]
    fn a_star_over_a_long_input_does_not_recurse() {
        // ^(?:ab)*$ over 200k repetitions: heap, not stack.
        let p = Pattern::new(seq(vec![Node::Start, star(text("ab")), Node::End]));
        let long = "ab".repeat(200_000);
        assert!(p.matches(&long));
        assert!(!p.matches(&format!("{long}a")));
    }
}
