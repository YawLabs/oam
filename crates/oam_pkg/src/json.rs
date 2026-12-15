//! A lossless JSON document.
//!
//! `serde_json::Value` keeps what a document *means*; it forgets how it was
//! written. Re-serialising a user's `package.json` through it reflows inline
//! arrays, rewrites `\u00e9` as `é`, respells numbers, and normalises every
//! blank between tokens. For a file the user also edits
//! by hand, and for a lockfile whose diff is reviewed, that is damage.
//!
//! This tree keeps the source instead. Every scalar remembers its exact
//! token, every object member and array element remembers the whitespace
//! around it, and the document remembers what came before and after the root
//! value (a byte-order mark, the trailing newline or its absence). Writing an
//! unedited document is therefore a concatenation of what was read: the round
//! trip is byte-identical by construction, for any valid JSON, however it was
//! formatted.
//!
//! Content that did not come from the source -- a member inserted by an edit,
//! a value built from a [`serde_json::Value`] -- has no whitespace of its own.
//! It is laid out when the document is written, in the document's detected
//! [`Style`], the way `JSON.stringify(value, null, indent)` would lay it out:
//! one member per line, one indent per level, `": "` after a key.
//!
//! Parsing is strict RFC 8259 with three deliberate refusals, each a named
//! error rather than a guess: a duplicate key in one object (which of the two
//! is "the" value is exactly the ambiguity a package manager must not paper
//! over), a `\u` escape that is half a surrogate pair (not representable as
//! text), and a number too large for a double.

use std::collections::HashSet;
use std::fmt;

/// How deep containers may nest. A real manifest or lockfile nests under ten
/// levels; the limit exists so a hostile file is a named error, not a stack
/// overflow.
pub const MAX_DEPTH: usize = 128;

// ── Errors ──────────────────────────────────────────────────────────────

/// Why a text is not a JSON document this layer accepts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JsonErrorKind {
    /// The bytes are not UTF-8.
    #[error("the file is not valid UTF-8")]
    InvalidUtf8,
    /// The text ended inside a value.
    #[error("unexpected end of input")]
    UnexpectedEof,
    /// A character that cannot start or continue the value being read.
    #[error("unexpected character {0:?}")]
    UnexpectedChar(char),
    /// Something other than whitespace follows the root value.
    #[error("unexpected content after the document's value")]
    TrailingContent,
    /// A number that does not follow the JSON grammar (`01`, `1.`, `-`).
    #[error("malformed number")]
    InvalidNumber,
    /// A number whose magnitude does not fit a double (`1e999`).
    #[error("number {0} is out of range")]
    NumberOutOfRange(String),
    /// A backslash followed by a character JSON gives no meaning to.
    #[error("invalid escape sequence in a string")]
    InvalidEscape,
    /// A `\u` escape naming half of a surrogate pair with no partner.
    #[error("a \\u escape names an unpaired surrogate")]
    UnpairedSurrogate,
    /// A raw control character (below U+0020) inside a string.
    #[error("unescaped control character in a string")]
    ControlCharacter,
    /// The same key twice in one object.
    #[error("duplicate key {0:?} in one object")]
    DuplicateKey(String),
    /// Containers nested past [`MAX_DEPTH`].
    #[error("nesting deeper than {MAX_DEPTH} levels")]
    TooDeep,
}

/// A parse failure and where in the text it happened (both 1-based; the
/// column counts characters, not bytes).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{kind} at line {line}, column {column}")]
pub struct JsonError {
    /// What went wrong.
    pub kind: JsonErrorKind,
    /// Line of the offending character.
    pub line: usize,
    /// Column of the offending character.
    pub column: usize,
}

// ── Style ───────────────────────────────────────────────────────────────

/// The line ending a document uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Newline {
    /// `\n`.
    Lf,
    /// `\r\n`.
    CrLf,
}

impl Newline {
    /// The characters of this line ending.
    pub fn as_str(self) -> &'static str {
        match self {
            Newline::Lf => "\n",
            Newline::CrLf => "\r\n",
        }
    }
}

/// The formatting a document was written in, detected once at parse time and
/// applied to content an edit adds.
///
/// Detection follows npm's own (`json-parse-even-better-errors`): the indent
/// is the whitespace in front of the first member of the root container, and
/// the line ending is the one that follows the opening bracket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Style {
    /// One level of indentation: two spaces, four, a tab, or whatever run of
    /// blanks the file uses. Empty means the document is written on one line
    /// (`{"a":1}`), and new content is then written without any whitespace,
    /// as `JSON.stringify` with an empty indent does.
    pub indent: String,
    /// The line ending between members.
    pub newline: Newline,
    /// Whether the text ends with a line ending. Informational for a parsed
    /// document (what follows the root value is kept verbatim either way);
    /// for a document built with [`Document::new`] it decides whether one is
    /// written.
    pub trailing_newline: bool,
}

impl Style {
    /// What npm writes when it has no file to copy a style from: two spaces,
    /// `\n`, and a trailing newline.
    pub fn npm_default() -> Self {
        Style {
            indent: "  ".to_string(),
            newline: Newline::Lf,
            trailing_newline: true,
        }
    }

    fn is_compact(&self) -> bool {
        self.indent.is_empty()
    }

    fn push_line_start(&self, out: &mut String, depth: usize) {
        if self.is_compact() {
            return;
        }
        out.push_str(self.newline.as_str());
        for _ in 0..depth {
            out.push_str(&self.indent);
        }
    }
}

/// Whitespace between two tokens: either exactly what the source had, or
/// "whatever the style says" for content that has no source.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ws {
    Canon,
    Raw(String),
}

// ── Nodes ───────────────────────────────────────────────────────────────

/// A JSON value with its source text.
#[derive(Debug, Clone)]
pub enum Node {
    /// `null`.
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// A number, kept as the digits the source wrote.
    Number(Number),
    /// A string, kept as the token the source wrote (escapes and all).
    String(Str),
    /// An array.
    Array(Array),
    /// An object.
    Object(Object),
}

/// A JSON number: the source token plus its numeric value.
#[derive(Debug, Clone)]
pub struct Number {
    raw: String,
    value: serde_json::Number,
}

impl Number {
    /// The token as written (`3`, `1.0`, `1e3`).
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// The value as a double.
    pub fn as_f64(&self) -> Option<f64> {
        self.value.as_f64()
    }

    /// The value as an unsigned integer, when it is one.
    pub fn as_u64(&self) -> Option<u64> {
        self.value.as_u64()
    }
}

/// A JSON string: the source token plus the text it decodes to.
#[derive(Debug, Clone)]
pub struct Str {
    raw: String,
    value: String,
}

impl Str {
    /// The decoded text.
    pub fn value(&self) -> &str {
        &self.value
    }

    /// The token as written, quotes and escapes included.
    pub fn raw(&self) -> &str {
        &self.raw
    }
}

impl Node {
    /// A string node, escaped the way `JSON.stringify` escapes.
    pub fn string(text: &str) -> Node {
        Node::String(Str {
            raw: quote(text),
            value: text.to_string(),
        })
    }

    /// An unsigned integer node.
    pub fn unsigned(n: u64) -> Node {
        Node::Number(Number {
            raw: n.to_string(),
            value: serde_json::Number::from(n),
        })
    }

    /// Builds a node from a `serde_json::Value`, keeping the value's key
    /// order. The node has no layout of its own; it is laid out in the
    /// document's style when written. Numbers are written as JavaScript
    /// writes them (`1`, not `1.0`; `1e+21`, not `1e21`).
    pub fn from_value(value: &serde_json::Value) -> Node {
        use serde_json::Value;
        match value {
            Value::Null => Node::Null,
            Value::Bool(b) => Node::Bool(*b),
            Value::Number(n) => Node::Number(Number {
                raw: js_number(n),
                value: n.clone(),
            }),
            Value::String(s) => Node::string(s),
            Value::Array(items) => {
                let mut array = Array::new();
                for item in items {
                    array.push(Node::from_value(item));
                }
                Node::Array(array)
            }
            Value::Object(map) => {
                let mut object = Object::new();
                for (key, item) in map {
                    object.set(key, Node::from_value(item));
                }
                Node::Object(object)
            }
        }
    }

    /// The value as a `serde_json::Value` (key order kept). This is a
    /// *reading* view: source formatting does not survive the conversion.
    pub fn to_value(&self) -> serde_json::Value {
        use serde_json::Value;
        match self {
            Node::Null => Value::Null,
            Node::Bool(b) => Value::Bool(*b),
            Node::Number(n) => Value::Number(n.value.clone()),
            Node::String(s) => Value::String(s.value.clone()),
            Node::Array(a) => Value::Array(a.iter().map(Node::to_value).collect()),
            Node::Object(o) => Value::Object(
                o.iter()
                    .map(|(key, value)| (key.to_string(), value.to_value()))
                    .collect(),
            ),
        }
    }

    /// The decoded text, when the node is a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Node::String(s) => Some(&s.value),
            _ => None,
        }
    }

    /// The boolean, when the node is one.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Node::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// The number, when the node is one.
    pub fn as_number(&self) -> Option<&Number> {
        match self {
            Node::Number(n) => Some(n),
            _ => None,
        }
    }

    /// The object, when the node is one.
    pub fn as_object(&self) -> Option<&Object> {
        match self {
            Node::Object(o) => Some(o),
            _ => None,
        }
    }

    /// The object, mutably, when the node is one.
    pub fn as_object_mut(&mut self) -> Option<&mut Object> {
        match self {
            Node::Object(o) => Some(o),
            _ => None,
        }
    }

    /// The array, when the node is one.
    pub fn as_array(&self) -> Option<&Array> {
        match self {
            Node::Array(a) => Some(a),
            _ => None,
        }
    }

    /// Whether the node is an object. (An array is not: this is the
    /// distinction npm's key ordering draws.)
    pub fn is_object(&self) -> bool {
        matches!(self, Node::Object(_))
    }

    fn write(&self, out: &mut String, style: &Style, depth: usize) {
        match self {
            Node::Null => out.push_str("null"),
            Node::Bool(true) => out.push_str("true"),
            Node::Bool(false) => out.push_str("false"),
            Node::Number(n) => out.push_str(&n.raw),
            Node::String(s) => out.push_str(&s.raw),
            Node::Array(a) => a.write(out, style, depth),
            Node::Object(o) => o.write(out, style, depth),
        }
    }
}

/// `JSON.stringify` for a string: `"`, `\` and the control characters are
/// escaped (short forms where JSON has one, lowercase `\u00xx` otherwise);
/// everything else, non-ASCII included, is written as itself.
fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A number the way JavaScript's `Number::toString` writes it, which is what
/// `JSON.stringify` -- and so npm -- emits. Every number goes through `f64`
/// first, because JS numbers are doubles: a `u64` above 2^53 is spelled as
/// the double nearest it (18446744073709551615 becomes 18446744073709552000).
fn js_number(n: &serde_json::Number) -> String {
    match n.as_f64() {
        // `serde_json::Number::as_f64` is `Some` for every u64, i64 and f64
        // it holds; a finite f64 is guaranteed without arbitrary precision.
        Some(f) if f.is_finite() => js_double(f),
        // Not reachable for a `serde_json::Number` built without arbitrary
        // precision; with it, the number's own text is the faithful rendering.
        _ => n.to_string(),
    }
}

/// ECMA-262 `Number::toString(10)` for a finite double.
fn js_double(f: f64) -> String {
    if f == 0.0 {
        return "0".to_string();
    }
    // `{:e}` prints the shortest digits that round-trip, as `d.ddde<exp>`:
    // the same digit string the JS algorithm starts from.
    let sci = format!("{:e}", f.abs());
    let (mantissa, exponent) = sci.split_once('e').unwrap_or((sci.as_str(), "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exponent: i64 = exponent.parse().unwrap_or(0);
    let k = digits.len() as i64;
    // The value is 0.<digits> x 10^n.
    let n = exponent + 1;
    let zeros = |count: i64| "0".repeat(count.max(0) as usize);
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", zeros(n - k))
    } else if 0 < n && n <= 21 {
        let (int, frac) = digits.split_at(n as usize);
        format!("{int}.{frac}")
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", zeros(-n))
    } else {
        let e = n - 1;
        let sign = if e < 0 { '-' } else { '+' };
        let (first, rest) = digits.split_at(1);
        if rest.is_empty() {
            format!("{first}e{sign}{}", e.abs())
        } else {
            format!("{first}.{rest}e{sign}{}", e.abs())
        }
    };
    if f < 0.0 { format!("-{body}") } else { body }
}

// ── Object ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Member {
    /// Whitespace between the opening brace (or the previous comma) and the
    /// key.
    before: Ws,
    /// The key token as written, quotes included.
    raw_key: String,
    /// The key, decoded.
    key: String,
    /// Whitespace between the key and the colon.
    after_key: Ws,
    /// Whitespace between the colon and the value.
    after_colon: Ws,
    value: Node,
    /// Whitespace between the value and the comma that follows it. (What
    /// precedes the closing brace belongs to the object, not to its last
    /// member, so removing or appending a member never strands it.)
    after: Ws,
}

/// A JSON object: its members in source order, each with its own layout.
#[derive(Debug, Clone)]
pub struct Object {
    members: Vec<Member>,
    /// Whitespace in front of the closing brace.
    close: Ws,
}

impl Default for Object {
    fn default() -> Self {
        Object::new()
    }
}

impl Object {
    /// An empty object.
    pub fn new() -> Object {
        Object {
            members: Vec::new(),
            close: Ws::Canon,
        }
    }

    /// Number of members.
    pub fn len(&self) -> usize {
        self.members.len()
    }

    /// Whether the object has no members.
    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    /// The keys, in order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.members.iter().map(|m| m.key.as_str())
    }

    /// The members, in order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Node)> {
        self.members.iter().map(|m| (m.key.as_str(), &m.value))
    }

    /// The index of `key`, if present.
    pub fn position(&self, key: &str) -> Option<usize> {
        self.members.iter().position(|m| m.key == key)
    }

    /// Whether `key` is present.
    pub fn contains_key(&self, key: &str) -> bool {
        self.position(key).is_some()
    }

    /// The value under `key`.
    pub fn get(&self, key: &str) -> Option<&Node> {
        self.members.iter().find(|m| m.key == key).map(|m| &m.value)
    }

    /// The value under `key`, mutably. Assigning through it replaces the
    /// value where it stands: the key, its position and the whitespace
    /// around it are kept.
    pub fn get_mut(&mut self, key: &str) -> Option<&mut Node> {
        self.members
            .iter_mut()
            .find(|m| m.key == key)
            .map(|m| &mut m.value)
    }

    /// Replaces the value under `key` in place, or appends a new member when
    /// the key is absent. Returns the previous value.
    pub fn set(&mut self, key: &str, value: Node) -> Option<Node> {
        match self.get_mut(key) {
            Some(slot) => Some(std::mem::replace(slot, value)),
            None => {
                self.insert_at(self.members.len(), key, value);
                None
            }
        }
    }

    /// Inserts a new member in front of the member currently at `index`
    /// (clamped to the end). A member already under `key` is removed first
    /// and its value returned; `index` then counts the members that remain.
    pub fn insert_at(&mut self, index: usize, key: &str, value: Node) -> Option<Node> {
        let previous = self.remove(key);
        if self.members.is_empty() {
            // `{}` has no line break to inherit; let the style place the
            // closing brace.
            self.close = Ws::Canon;
        }
        let index = index.min(self.members.len());
        self.members.insert(
            index,
            Member {
                before: Ws::Canon,
                raw_key: quote(key),
                key: key.to_string(),
                after_key: Ws::Canon,
                after_colon: Ws::Canon,
                value,
                after: Ws::Canon,
            },
        );
        previous
    }

    /// Removes the member under `key`, returning its value.
    pub fn remove(&mut self, key: &str) -> Option<Node> {
        let index = self.position(key)?;
        let member = self.members.remove(index);
        if self.members.is_empty() {
            // An emptied object is written `{}`, not `{` newline `}`.
            self.close = Ws::Canon;
        }
        Some(member.value)
    }

    /// Reorders the members by a sort key computed from each (stable: equal
    /// keys keep their relative order). Each member keeps its own layout.
    /// Nothing is reordered if computing any key fails.
    pub fn try_sort_by_key<K: Ord, E>(
        &mut self,
        mut key_of: impl FnMut(&str, &Node) -> Result<K, E>,
    ) -> Result<(), E> {
        let mut keys = Vec::with_capacity(self.members.len());
        for member in &self.members {
            keys.push(key_of(&member.key, &member.value)?);
        }
        let mut paired: Vec<(K, Member)> = keys
            .into_iter()
            .zip(std::mem::take(&mut self.members))
            .collect();
        paired.sort_by(|a, b| a.0.cmp(&b.0));
        self.members = paired.into_iter().map(|(_, member)| member).collect();
        Ok(())
    }

    /// Drops the source whitespace of this object's own members (not of
    /// their values), so the object is laid out in the document's style: one
    /// member per line. Used on a map an edit has re-sorted, where the old
    /// per-member whitespace no longer describes the new order.
    pub fn reset_layout(&mut self) {
        for member in &mut self.members {
            member.before = Ws::Canon;
            member.after_key = Ws::Canon;
            member.after_colon = Ws::Canon;
            member.after = Ws::Canon;
        }
        self.close = Ws::Canon;
    }

    fn write(&self, out: &mut String, style: &Style, depth: usize) {
        out.push('{');
        for (index, member) in self.members.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            match &member.before {
                Ws::Raw(text) => out.push_str(text),
                Ws::Canon => style.push_line_start(out, depth + 1),
            }
            out.push_str(&member.raw_key);
            if let Ws::Raw(text) = &member.after_key {
                out.push_str(text);
            }
            out.push(':');
            match &member.after_colon {
                Ws::Raw(text) => out.push_str(text),
                Ws::Canon if style.is_compact() => {}
                Ws::Canon => out.push(' '),
            }
            member.value.write(out, style, depth + 1);
            if let Ws::Raw(text) = &member.after {
                out.push_str(text);
            }
        }
        match &self.close {
            Ws::Raw(text) => out.push_str(text),
            Ws::Canon if self.members.is_empty() => {}
            Ws::Canon => style.push_line_start(out, depth),
        }
        out.push('}');
    }
}

// ── Array ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Item {
    before: Ws,
    value: Node,
    after: Ws,
}

/// A JSON array: its elements in order, each with its own layout.
#[derive(Debug, Clone)]
pub struct Array {
    items: Vec<Item>,
    close: Ws,
}

impl Default for Array {
    fn default() -> Self {
        Array::new()
    }
}

impl Array {
    /// An empty array.
    pub fn new() -> Array {
        Array {
            items: Vec::new(),
            close: Ws::Canon,
        }
    }

    /// Number of elements.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether the array has no elements.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The elements, in order.
    pub fn iter(&self) -> impl Iterator<Item = &Node> {
        self.items.iter().map(|item| &item.value)
    }

    /// The element at `index`.
    pub fn get(&self, index: usize) -> Option<&Node> {
        self.items.get(index).map(|item| &item.value)
    }

    /// Appends an element.
    pub fn push(&mut self, value: Node) {
        if self.items.is_empty() {
            self.close = Ws::Canon;
        }
        self.items.push(Item {
            before: Ws::Canon,
            value,
            after: Ws::Canon,
        });
    }

    fn write(&self, out: &mut String, style: &Style, depth: usize) {
        out.push('[');
        for (index, item) in self.items.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            match &item.before {
                Ws::Raw(text) => out.push_str(text),
                Ws::Canon => style.push_line_start(out, depth + 1),
            }
            item.value.write(out, style, depth + 1);
            if let Ws::Raw(text) = &item.after {
                out.push_str(text);
            }
        }
        match &self.close {
            Ws::Raw(text) => out.push_str(text),
            Ws::Canon if self.items.is_empty() => {}
            Ws::Canon => style.push_line_start(out, depth),
        }
        out.push(']');
    }
}

// ── Document ────────────────────────────────────────────────────────────

/// A whole JSON text: the root value plus what surrounds it.
#[derive(Debug, Clone)]
pub struct Document {
    /// Whether the text began with a UTF-8 byte-order mark. npm strips one
    /// on read and never writes it back; this layer keeps the file as it is.
    bom: bool,
    /// Whitespace before the root value.
    lead: String,
    root: Node,
    /// Whitespace after the root value: normally the trailing newline.
    trail: String,
    style: Style,
}

impl Document {
    /// Parses a JSON text.
    pub fn parse(bytes: &[u8]) -> Result<Document, JsonError> {
        let text = std::str::from_utf8(bytes).map_err(|e| {
            let valid = String::from_utf8_lossy(&bytes[..e.valid_up_to()]);
            error_at(&valid, valid.len(), JsonErrorKind::InvalidUtf8)
        })?;
        let (bom, body) = match text.strip_prefix('\u{feff}') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let mut parser = Parser {
            src: body,
            pos: 0,
            depth: 0,
        };
        let lead = parser.whitespace().to_string();
        let root = parser.value()?;
        let trail = parser.whitespace().to_string();
        if parser.pos != body.len() {
            return Err(parser.error(JsonErrorKind::TrailingContent));
        }
        let style = detect_style(&root, &trail);
        Ok(Document {
            bom,
            lead,
            root,
            trail,
            style,
        })
    }

    /// A new document around `root`, written in `style`.
    pub fn new(root: Node, style: Style) -> Document {
        let trail = if style.trailing_newline {
            style.newline.as_str().to_string()
        } else {
            String::new()
        };
        Document {
            bom: false,
            lead: String::new(),
            root,
            trail,
            style,
        }
    }

    /// The root value.
    pub fn root(&self) -> &Node {
        &self.root
    }

    /// The root value, mutably.
    pub fn root_mut(&mut self) -> &mut Node {
        &mut self.root
    }

    /// The style the document was written in.
    pub fn style(&self) -> &Style {
        &self.style
    }

    /// The document as a plain JSON value.
    ///
    /// A lossy view in the only sense that matters here: the result carries
    /// the document's content, not its formatting. It is what the root
    /// lockfile entry is written from, and what a caller that wants to read
    /// values rather than edit them should use. Editing the result does not
    /// edit the document.
    pub fn to_value(&self) -> serde_json::Value {
        self.root.to_value()
    }

    /// The document as bytes, ready to write.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.to_string().into_bytes()
    }
}

/// Writes the document. For one that was parsed and not edited, this is the
/// input, byte for byte.
impl fmt::Display for Document {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = String::new();
        if self.bom {
            out.push('\u{feff}');
        }
        out.push_str(&self.lead);
        self.root.write(&mut out, &self.style, 0);
        out.push_str(&self.trail);
        f.write_str(&out)
    }
}

/// npm's rule (`json-parse-even-better-errors`): a line break after the
/// opening bracket means "indented by whatever precedes the first member";
/// no line break means "one line, no whitespace"; an empty container, which
/// shows neither, gets the defaults.
fn detect_style(root: &Node, trail: &str) -> Style {
    let trailing_newline = trail.ends_with('\n');
    let trail_newline = if trail.contains("\r\n") {
        Newline::CrLf
    } else {
        Newline::Lf
    };
    let first_before = match root {
        Node::Object(o) => o.members.first().map(|m| &m.before),
        Node::Array(a) => a.items.first().map(|i| &i.before),
        _ => None,
    };
    let Some(Ws::Raw(before)) = first_before else {
        return Style {
            newline: trail_newline,
            trailing_newline,
            ..Style::npm_default()
        };
    };
    match before.rfind('\n') {
        Some(last) => Style {
            indent: before[last + 1..].to_string(),
            newline: if before.contains("\r\n") {
                Newline::CrLf
            } else {
                Newline::Lf
            },
            trailing_newline,
        },
        None => Style {
            indent: String::new(),
            newline: trail_newline,
            trailing_newline,
        },
    }
}

// ── Parser ──────────────────────────────────────────────────────────────

fn error_at(src: &str, pos: usize, kind: JsonErrorKind) -> JsonError {
    let before = &src[..pos.min(src.len())];
    let line = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let column = before[line_start..].chars().count() + 1;
    JsonError { kind, line, column }
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn error(&self, kind: JsonErrorKind) -> JsonError {
        error_at(self.src, self.pos, kind)
    }

    fn peek(&self) -> Option<u8> {
        self.src.as_bytes().get(self.pos).copied()
    }

    /// The error for "this is not what belongs here": end of input, or the
    /// character at the cursor.
    fn unexpected(&self) -> JsonError {
        match self.src[self.pos..].chars().next() {
            Some(c) => self.error(JsonErrorKind::UnexpectedChar(c)),
            None => self.error(JsonErrorKind::UnexpectedEof),
        }
    }

    /// Consumes JSON whitespace (space, tab, line feed, carriage return --
    /// nothing else is whitespace in JSON) and returns it.
    fn whitespace(&mut self) -> &'a str {
        let start = self.pos;
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
        &self.src[start..self.pos]
    }

    fn value(&mut self) -> Result<Node, JsonError> {
        match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => self.string().map(Node::String),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(b't') => self.literal("true", Node::Bool(true)),
            Some(b'f') => self.literal("false", Node::Bool(false)),
            Some(b'n') => self.literal("null", Node::Null),
            _ => Err(self.unexpected()),
        }
    }

    fn literal(&mut self, word: &str, node: Node) -> Result<Node, JsonError> {
        if self.src[self.pos..].starts_with(word) {
            self.pos += word.len();
            Ok(node)
        } else {
            Err(self.unexpected())
        }
    }

    fn enter(&mut self) -> Result<(), JsonError> {
        if self.depth >= MAX_DEPTH {
            return Err(self.error(JsonErrorKind::TooDeep));
        }
        self.depth += 1;
        Ok(())
    }

    fn object(&mut self) -> Result<Node, JsonError> {
        self.enter()?;
        self.pos += 1; // '{'
        let mut members: Vec<Member> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut before = self.whitespace();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Node::Object(Object {
                members,
                close: Ws::Raw(before.to_string()),
            }));
        }
        loop {
            if self.peek() != Some(b'"') {
                return Err(self.unexpected());
            }
            let key_start = self.pos;
            let key = self.string()?;
            if !seen.insert(key.value.clone()) {
                self.pos = key_start;
                return Err(self.error(JsonErrorKind::DuplicateKey(key.value)));
            }
            let after_key = self.whitespace();
            if self.peek() != Some(b':') {
                return Err(self.unexpected());
            }
            self.pos += 1;
            let after_colon = self.whitespace();
            let value = self.value()?;
            let after = self.whitespace();
            let mut member = Member {
                before: Ws::Raw(before.to_string()),
                raw_key: key.raw,
                key: key.value,
                after_key: Ws::Raw(after_key.to_string()),
                after_colon: Ws::Raw(after_colon.to_string()),
                value,
                after: Ws::Raw(after.to_string()),
            };
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    members.push(member);
                    before = self.whitespace();
                }
                Some(b'}') => {
                    self.pos += 1;
                    member.after = Ws::Raw(String::new());
                    members.push(member);
                    self.depth -= 1;
                    return Ok(Node::Object(Object {
                        members,
                        close: Ws::Raw(after.to_string()),
                    }));
                }
                _ => return Err(self.unexpected()),
            }
        }
    }

    fn array(&mut self) -> Result<Node, JsonError> {
        self.enter()?;
        self.pos += 1; // '['
        let mut items: Vec<Item> = Vec::new();
        let mut before = self.whitespace();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Node::Array(Array {
                items,
                close: Ws::Raw(before.to_string()),
            }));
        }
        loop {
            let value = self.value()?;
            let after = self.whitespace();
            let mut item = Item {
                before: Ws::Raw(before.to_string()),
                value,
                after: Ws::Raw(after.to_string()),
            };
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    items.push(item);
                    before = self.whitespace();
                }
                Some(b']') => {
                    self.pos += 1;
                    item.after = Ws::Raw(String::new());
                    items.push(item);
                    self.depth -= 1;
                    return Ok(Node::Array(Array {
                        items,
                        close: Ws::Raw(after.to_string()),
                    }));
                }
                _ => return Err(self.unexpected()),
            }
        }
    }

    fn number(&mut self) -> Result<Node, JsonError> {
        let start = self.pos;
        let digits = |p: &mut Parser<'a>| {
            let from = p.pos;
            while matches!(p.peek(), Some(b'0'..=b'9')) {
                p.pos += 1;
            }
            p.pos - from
        };
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                digits(self);
            }
            _ => return Err(self.error(JsonErrorKind::InvalidNumber)),
        }
        if matches!(self.peek(), Some(b'0'..=b'9')) {
            // A leading zero followed by more digits (`01`).
            return Err(self.error(JsonErrorKind::InvalidNumber));
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if digits(self) == 0 {
                return Err(self.error(JsonErrorKind::InvalidNumber));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if digits(self) == 0 {
                return Err(self.error(JsonErrorKind::InvalidNumber));
            }
        }
        let raw = &self.src[start..self.pos];
        match serde_json::from_str::<serde_json::Number>(raw) {
            Ok(value) => Ok(Node::Number(Number {
                raw: raw.to_string(),
                value,
            })),
            Err(_) => {
                self.pos = start;
                Err(self.error(JsonErrorKind::NumberOutOfRange(raw.to_string())))
            }
        }
    }

    /// The four hex digits of a `\u` escape.
    fn hex4(&mut self) -> Result<u32, JsonError> {
        let Some(digits) = self.src.as_bytes().get(self.pos..self.pos + 4) else {
            self.pos = self.src.len();
            return Err(self.error(JsonErrorKind::UnexpectedEof));
        };
        let mut unit = 0u32;
        for digit in digits {
            match (*digit as char).to_digit(16) {
                Some(d) => unit = unit * 16 + d,
                None => return Err(self.error(JsonErrorKind::InvalidEscape)),
            }
        }
        self.pos += 4;
        Ok(unit)
    }

    fn string(&mut self) -> Result<Str, JsonError> {
        let start = self.pos;
        self.pos += 1; // opening quote
        let mut value = String::new();
        loop {
            let run = self.pos;
            while !matches!(self.peek(), None | Some(b'"' | b'\\' | 0..=0x1f)) {
                self.pos += 1;
            }
            value.push_str(&self.src[run..self.pos]);
            match self.peek() {
                None => return Err(self.error(JsonErrorKind::UnexpectedEof)),
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(Str {
                        raw: self.src[start..self.pos].to_string(),
                        value,
                    });
                }
                Some(b'\\') => {
                    let escape_at = self.pos;
                    self.pos += 1;
                    let Some(code) = self.peek() else {
                        return Err(self.error(JsonErrorKind::UnexpectedEof));
                    };
                    self.pos += 1;
                    match code {
                        b'"' => value.push('"'),
                        b'\\' => value.push('\\'),
                        b'/' => value.push('/'),
                        b'b' => value.push('\u{08}'),
                        b'f' => value.push('\u{0c}'),
                        b'n' => value.push('\n'),
                        b'r' => value.push('\r'),
                        b't' => value.push('\t'),
                        b'u' => {
                            let unit = self.hex4()?;
                            let scalar = match unit {
                                0xd800..=0xdbff => {
                                    // A high surrogate must be followed by
                                    // an escaped low one.
                                    if !self.src[self.pos..].starts_with("\\u") {
                                        self.pos = escape_at;
                                        return Err(self.error(JsonErrorKind::UnpairedSurrogate));
                                    }
                                    self.pos += 2;
                                    let low = self.hex4()?;
                                    if !(0xdc00..=0xdfff).contains(&low) {
                                        self.pos = escape_at;
                                        return Err(self.error(JsonErrorKind::UnpairedSurrogate));
                                    }
                                    0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00)
                                }
                                0xdc00..=0xdfff => {
                                    self.pos = escape_at;
                                    return Err(self.error(JsonErrorKind::UnpairedSurrogate));
                                }
                                other => other,
                            };
                            match char::from_u32(scalar) {
                                Some(c) => value.push(c),
                                None => {
                                    self.pos = escape_at;
                                    return Err(self.error(JsonErrorKind::InvalidEscape));
                                }
                            }
                        }
                        _ => {
                            self.pos = escape_at;
                            return Err(self.error(JsonErrorKind::InvalidEscape));
                        }
                    }
                }
                Some(_) => return Err(self.error(JsonErrorKind::ControlCharacter)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(text: &str) {
        let doc = Document::parse(text.as_bytes()).unwrap_or_else(|e| panic!("{text:?}: {e}"));
        assert_eq!(doc.to_string(), text, "round trip of {text:?}");
    }

    fn kind(text: &str) -> JsonErrorKind {
        Document::parse(text.as_bytes())
            .expect_err("should not parse")
            .kind
    }

    // The law, on formatting no tool would produce: every blank, escape and
    // number spelling is the user's and comes back untouched.
    #[test]
    fn any_formatting_round_trips() {
        for text in [
            "{}",
            "[]",
            "{}\n",
            "{ }",
            "[\n]\n",
            "null",
            " true\n\n",
            "\"a\\u00e9\\/b\"",
            "-0.0e+10",
            "{\"a\":1}",
            "{\"a\": 1, \"b\": [1,2 , 3 ], \"c\" :\t{ \"d\" : null }}",
            "{\n\t\"a\": 1,\n\t\"b\": {\n\t\t\"c\": []\n\t}\n}\n",
            "{\r\n  \"a\": \"x\",\r\n  \"b\": 1.50\r\n}\r\n",
            "\u{feff}{\n  \"a\": 1\n}\n",
            "{\n  \"files\": [\"a\", \"b\"],\n\n  \"k\": \"\\ud83d\\ude00 \u{1f600} \\u0041\"\n}",
            "   [ 1E5 , 1e-5,0 ,-1 , 1.25e+3 ]   ",
        ] {
            round_trip(text);
        }
    }

    #[test]
    fn strings_decode() {
        let doc =
            Document::parse(br#"["\"\\\/\b\f\n\r\t", "\u00e9\u0041", "\ud83d\ude00", "\u0000"]"#)
                .unwrap();
        let items: Vec<&str> = doc
            .root()
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_str().unwrap())
            .collect();
        assert_eq!(
            items,
            ["\"\\/\u{08}\u{0c}\n\r\t", "éA", "\u{1f600}", "\u{0}"]
        );
    }

    #[test]
    fn malformed_input_is_a_named_error() {
        use JsonErrorKind::*;
        assert_eq!(kind(""), UnexpectedEof);
        assert_eq!(kind("   "), UnexpectedEof);
        assert_eq!(kind("{"), UnexpectedEof);
        assert_eq!(kind("[1,"), UnexpectedEof);
        assert_eq!(kind("\"abc"), UnexpectedEof);
        assert_eq!(kind("\"\\u00"), UnexpectedEof);
        assert_eq!(kind("{\"a\" 1}"), UnexpectedChar('1'));
        assert_eq!(kind("{a: 1}"), UnexpectedChar('a'));
        assert_eq!(kind("{\"a\": 1,}"), UnexpectedChar('}'));
        assert_eq!(kind("[1,]"), UnexpectedChar(']'));
        assert_eq!(kind("[1 2]"), UnexpectedChar('2'));
        assert_eq!(kind("tru"), UnexpectedChar('t'));
        assert_eq!(kind("// c\n{}"), UnexpectedChar('/'));
        assert_eq!(kind("'a'"), UnexpectedChar('\''));
        assert_eq!(kind("{} x"), TrailingContent);
        assert_eq!(kind("{}{}"), TrailingContent);
        // A form feed or a no-break space is not JSON whitespace.
        assert_eq!(kind("{}\u{0c}"), TrailingContent);
        assert_eq!(kind("\u{a0}{}"), UnexpectedChar('\u{a0}'));
        assert_eq!(kind("01"), InvalidNumber);
        assert_eq!(kind("-"), InvalidNumber);
        assert_eq!(kind("1."), InvalidNumber);
        assert_eq!(kind("1e"), InvalidNumber);
        assert_eq!(kind("[.5]"), UnexpectedChar('.'));
        assert_eq!(kind("+1"), UnexpectedChar('+'));
        assert_eq!(kind("1e999"), NumberOutOfRange("1e999".to_string()));
        assert_eq!(kind("\"\\x\""), InvalidEscape);
        assert_eq!(kind("\"\\u12g4\""), InvalidEscape);
        assert_eq!(kind("\"\\ud83d\""), UnpairedSurrogate);
        assert_eq!(kind("\"\\ud83d\\u0041\""), UnpairedSurrogate);
        assert_eq!(kind("\"\\ude00\""), UnpairedSurrogate);
        assert_eq!(kind("\"a\tb\""), ControlCharacter);
        assert_eq!(kind("\"a\nb\""), ControlCharacter);
        assert_eq!(
            kind("{\"a\": 1, \"b\": 2, \"a\": 3}"),
            DuplicateKey("a".to_string())
        );
        // The same key spelled with an escape is still the same key.
        assert_eq!(
            kind("{\"a\": 1, \"\\u0061\": 3}"),
            DuplicateKey("a".to_string())
        );
        assert_eq!(
            Document::parse(b"{\"a\": \"\xff\"}").unwrap_err().kind,
            InvalidUtf8
        );
    }

    #[test]
    fn errors_carry_a_position() {
        let err = Document::parse("{\n  \"a\": 1,\n  \"é\": tru\n}".as_bytes()).unwrap_err();
        assert_eq!((err.line, err.column), (3, 8));
        assert_eq!(
            err.to_string(),
            "unexpected character 't' at line 3, column 8"
        );
        let err = Document::parse(b"{\n  \"a\": 1,\n  \"a\": 2\n}").unwrap_err();
        assert_eq!((err.line, err.column), (3, 3));
        let err = Document::parse(b"{\n\"k\": \"\xff\"}").unwrap_err();
        assert_eq!((err.line, err.column), (2, 7));
    }

    #[test]
    fn nesting_is_bounded() {
        let ok = format!("{}{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        round_trip(&ok);
        let deep = format!("{}{}", "[".repeat(MAX_DEPTH + 1), "]".repeat(MAX_DEPTH + 1));
        assert_eq!(kind(&deep), JsonErrorKind::TooDeep);
        let deep = "{\"a\":".repeat(MAX_DEPTH + 1);
        assert_eq!(kind(&deep), JsonErrorKind::TooDeep);
    }

    #[test]
    fn style_is_detected_as_npm_detects_it() {
        let style = |text: &str| Document::parse(text.as_bytes()).unwrap().style().clone();
        let s = style("{\n  \"a\": 1\n}\n");
        assert_eq!(
            (s.indent.as_str(), s.newline, s.trailing_newline),
            ("  ", Newline::Lf, true)
        );
        let s = style("{\n    \"a\": 1\n}");
        assert_eq!(
            (s.indent.as_str(), s.newline, s.trailing_newline),
            ("    ", Newline::Lf, false)
        );
        let s = style("{\r\n\t\"a\": 1\r\n}\r\n");
        assert_eq!(
            (s.indent.as_str(), s.newline, s.trailing_newline),
            ("\t", Newline::CrLf, true)
        );
        let s = style("[\n   1\n]\n");
        assert_eq!(s.indent, "   ");
        // One line: no indent, and new content is written without blanks.
        let s = style("{\"a\": 1}\n");
        assert_eq!(s.indent, "");
        // Empty containers show no style: npm's defaults, but the trailing
        // line ending is still evidence.
        let s = style("{}\r\n");
        assert_eq!(
            (s.indent.as_str(), s.newline, s.trailing_newline),
            ("  ", Newline::CrLf, true)
        );
        let s = style("{}");
        assert_eq!(
            (s.indent.as_str(), s.newline, s.trailing_newline),
            ("  ", Newline::Lf, false)
        );
    }

    fn edited(text: &str, edit: impl FnOnce(&mut Object)) -> String {
        let mut doc = Document::parse(text.as_bytes()).unwrap();
        edit(doc.root_mut().as_object_mut().unwrap());
        doc.to_string()
    }

    // An edit rewrites the member it touches and nothing else, in the
    // document's own indent and line ending.
    #[test]
    fn edits_are_local_and_follow_the_style() {
        let src = "{\n\t\"a\": [1,2],\n\t\"z\":   {\"k\": 1}\n}\n";
        assert_eq!(
            edited(src, |o| {
                o.set(
                    "n",
                    Node::from_value(&serde_json::json!({"x": [true, null], "y": {}})),
                );
            }),
            "{\n\t\"a\": [1,2],\n\t\"z\":   {\"k\": 1},\n\t\"n\": {\n\t\t\"x\": [\n\t\t\ttrue,\n\t\t\tnull\n\t\t],\n\t\t\"y\": {}\n\t}\n}\n"
        );
        assert_eq!(
            edited(src, |o| {
                o.insert_at(0, "first", Node::string("v"));
            }),
            "{\n\t\"first\": \"v\",\n\t\"a\": [1,2],\n\t\"z\":   {\"k\": 1}\n}\n"
        );
        // Replacing a value keeps the odd blanks after its colon.
        assert_eq!(
            edited(src, |o| {
                o.set("z", Node::unsigned(7));
            }),
            "{\n\t\"a\": [1,2],\n\t\"z\":   7\n}\n"
        );
        assert_eq!(
            edited(src, |o| {
                o.remove("z");
            }),
            "{\n\t\"a\": [1,2]\n}\n"
        );
        assert_eq!(
            edited(src, |o| {
                o.remove("a");
            }),
            "{\n\t\"z\":   {\"k\": 1}\n}\n"
        );
        let crlf = "{\r\n    \"a\": 1\r\n}\r\n";
        assert_eq!(
            edited(crlf, |o| {
                o.set("b", Node::from_value(&serde_json::json!({"c": 2})));
            }),
            "{\r\n    \"a\": 1,\r\n    \"b\": {\r\n        \"c\": 2\r\n    }\r\n}\r\n"
        );
    }

    // `{}` gains a line break with its first member and loses it with its
    // last, as JSON.stringify writes both.
    #[test]
    fn emptying_and_filling_an_object() {
        assert_eq!(
            edited("{\n  \"a\": 1\n}\n", |o| {
                o.remove("a");
            }),
            "{}\n"
        );
        assert_eq!(
            edited("{}\n", |o| {
                o.set("a", Node::Bool(true));
            }),
            "{\n  \"a\": true\n}\n"
        );
        assert_eq!(
            edited("{ }", |o| {
                o.set("a", Node::Null);
            }),
            "{\n  \"a\": null\n}"
        );
        // A one-line document stays one line, with no blanks, as npm
        // re-serialises it.
        assert_eq!(
            edited("{\"a\":1}", |o| {
                o.set("b", Node::from_value(&serde_json::json!({"c": [1]})));
            }),
            "{\"a\":1,\"b\":{\"c\":[1]}}"
        );
    }

    #[test]
    fn insert_at_moves_an_existing_key() {
        let out = edited("{\n  \"a\": 1,\n  \"b\": 2,\n  \"c\": 3\n}", |o| {
            let old = o.insert_at(0, "c", Node::unsigned(9));
            assert_eq!(
                old.and_then(|n| n.as_number().and_then(Number::as_u64)),
                Some(3)
            );
            // Past the end clamps.
            assert!(o.insert_at(99, "d", Node::unsigned(4)).is_none());
        });
        assert_eq!(
            out,
            "{\n  \"c\": 9,\n  \"a\": 1,\n  \"b\": 2,\n  \"d\": 4\n}"
        );
    }

    #[test]
    fn sorting_is_stable_and_all_or_nothing() {
        let src = "{\n  \"b\": 1,\n  \"a\": 2,\n  \"c\": 3\n}";
        let mut doc = Document::parse(src.as_bytes()).unwrap();
        let object = doc.root_mut().as_object_mut().unwrap();
        let failed: Result<(), &str> = object.try_sort_by_key(|key, _| {
            if key == "c" {
                Err("no")
            } else {
                Ok(key.to_string())
            }
        });
        assert_eq!(failed, Err("no"));
        assert_eq!(object.keys().collect::<Vec<_>>(), ["b", "a", "c"]);
        let sorted: Result<(), ()> = object.try_sort_by_key(|key, _| Ok(key.to_string()));
        assert_eq!(sorted, Ok(()));
        assert_eq!(
            doc.to_string(),
            "{\n  \"a\": 2,\n  \"b\": 1,\n  \"c\": 3\n}"
        );
    }

    #[test]
    fn reset_layout_reflows_only_the_object_itself() {
        let out = edited("{ \"b\" : [1,2],\"a\":{\"x\":1} }", |o| o.reset_layout());
        // The document is one line (no indent), so the canonical layout is
        // the compact one; the nested values keep their own text.
        assert_eq!(out, "{\"b\":[1,2],\"a\":{\"x\":1}}");
        let out = edited("{\n  \"m\": { \"b\" : 1,\"a\":[ 2 ] }\n}", |o| {
            o.get_mut("m")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .reset_layout();
        });
        assert_eq!(
            out,
            "{\n  \"m\": {\n    \"b\": 1,\n    \"a\": [ 2 ]\n  }\n}"
        );
    }

    #[test]
    fn new_strings_are_escaped_like_json_stringify() {
        assert_eq!(quote("plain"), "\"plain\"");
        assert_eq!(quote("a\"b\\c/d"), "\"a\\\"b\\\\c/d\"");
        assert_eq!(quote("\u{08}\u{0c}\n\r\t"), "\"\\b\\f\\n\\r\\t\"");
        assert_eq!(quote("\u{0}\u{1f}\u{7f}"), "\"\\u0000\\u001f\u{7f}\"");
        assert_eq!(quote("é\u{2028}\u{1f600}"), "\"é\u{2028}\u{1f600}\"");
        // And a key with an escape round-trips through the tree.
        let out = edited("{}", |o| {
            o.set("a\"b", Node::string("\t"));
        });
        assert_eq!(out, "{\n  \"a\\\"b\": \"\\t\"\n}");
    }

    #[test]
    fn new_numbers_are_written_like_javascript() {
        let js = |text: &str| {
            let value: serde_json::Value = serde_json::from_str(text).unwrap();
            match Node::from_value(&value) {
                Node::Number(n) => n.raw,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(js("3"), "3");
        assert_eq!(js("-7"), "-7");
        // JS parses the u64 max literal as a double: 18446744073709552000.
        assert_eq!(js("18446744073709551615"), "18446744073709552000");
        assert_eq!(js("9007199254740993"), "9007199254740992");
        // Large negative integers go through the double too, exactly as JS's
        // Number::toString spells them.
        assert_eq!(js("-9223372036854775808"), "-9223372036854776000");
        assert_eq!(js("-9007199254740993"), "-9007199254740992");
        assert_eq!(js("1.0"), "1");
        assert_eq!(js("-0.0"), "0");
        assert_eq!(js("1.5"), "1.5");
        assert_eq!(js("-123.456"), "-123.456");
        assert_eq!(js("100.0"), "100");
        assert_eq!(js("0.000001"), "0.000001");
        assert_eq!(js("0.0000001"), "1e-7");
        assert_eq!(js("1.5e-10"), "1.5e-10");
        assert_eq!(js("1e21"), "1e+21");
        assert_eq!(js("1e20"), "100000000000000000000");
        // Straight from a double: serde_json's default float parser may land
        // one unit in the last place away from a 17-digit literal.
        assert_eq!(js_double(123456789012345680000.0), "123456789012345680000");
        assert_eq!(js_double(-2.5e-7), "-2.5e-7");
        assert_eq!(js_double(f64::MAX), "1.7976931348623157e+308");
        assert_eq!(js_double(5e-324), "5e-324");
        assert_eq!(js("1.2345e25"), "1.2345e+25");
        assert_eq!(js("0.1"), "0.1");
    }

    #[test]
    fn value_view_keeps_order_and_meaning() {
        let doc = Document::parse(br#"{"b": [1, 2.5, "x"], "a": {"n": null, "t": true}}"#).unwrap();
        let value = doc.root().to_value();
        assert_eq!(
            value,
            serde_json::json!({"b": [1, 2.5, "x"], "a": {"n": null, "t": true}})
        );
        assert_eq!(
            value.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["b", "a"]
        );
        // And back: a built node written in a fresh document.
        let rebuilt = Document::new(Node::from_value(&value), Style::npm_default());
        assert_eq!(
            rebuilt.to_string(),
            "{\n  \"b\": [\n    1,\n    2.5,\n    \"x\"\n  ],\n  \"a\": {\n    \"n\": null,\n    \"t\": true\n  }\n}\n"
        );
    }

    #[test]
    fn arrays_read_and_grow() {
        let mut doc = Document::parse(b"{\n  \"os\": [\"darwin\"],\n  \"none\": []\n}").unwrap();
        let root = doc.root_mut().as_object_mut().unwrap();
        let os = root.get("os").unwrap().as_array().unwrap();
        assert_eq!((os.len(), os.is_empty()), (1, false));
        assert_eq!(os.get(0).and_then(Node::as_str), Some("darwin"));
        assert!(os.get(1).is_none());
        if let Some(Node::Array(none)) = root.get_mut("none") {
            none.push(Node::string("x"));
        }
        assert_eq!(
            doc.to_string(),
            "{\n  \"os\": [\"darwin\"],\n  \"none\": [\n    \"x\"\n  ]\n}"
        );
    }
}
