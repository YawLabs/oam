//! `package-lock.json`, lockfileVersion 3, read and written without loss.
//!
//! The installer's own reader (`oam_loader::install`) deserialises the nine
//! fields it needs into a `HashMap` and drops the rest. That is right for
//! installing and fatal for writing: a lockfile saved through it would lose
//! `engines`, `funding`, `peerDependencies`, the key order and the user's
//! formatting. This module is the writing side. It keeps the whole file as a
//! lossless [`json::Document`](crate::json::Document) and layers typed access
//! on top, so:
//!
//! * **Read then write with no edits is byte-identical.** Every field, known
//!   or not, and every blank survives. This is the property that protects a
//!   user's lockfile, and the test suite holds it over a corpus written by
//!   the real npm.
//! * **An edit touches only what it names.** Changing one entry's `version`
//!   rewrites that one token.
//! * **New content lands where npm would put it.** npm serialises a lockfile
//!   through `json-stringify-nice`, which orders the keys of *every* object,
//!   at every depth, by one rule. This module applies the same rule when it
//!   inserts (see [canonical order](#canonical-order)), so a lockfile oam
//!   writes is not reshuffled by the next `npm install`.
//!
//! Values are never normalised. A range like `">= 4.11"`, an `engines` map, a
//! `funding` array are passed through as given.
//!
//! # Canonical order
//!
//! Derived from the npm-written fixtures and from npm's source
//! (`json-stringify-nice` as called by `@npmcli/arborist`'s `shrinkwrap.js`).
//! Within one object, keys are ordered by, in turn:
//!
//! 1. Keys that are JavaScript array indices (`"0"`, `"42"`) first, in
//!    numeric order -- a property of JS objects, not of npm.
//! 2. Members whose value is **not an object** before members whose value is
//!    one. (Arrays count as not-objects.) This is why an entry reads
//!    `version, resolved, integrity, dev, license, os` and only then
//!    `dependencies, bin, engines`.
//! 3. The preferred keys, in this order: `name`, `version`,
//!    `lockfileVersion`, `resolved`, `integrity`, `requires`, `packages`,
//!    `dependencies`. They are preferred in every object, which has a
//!    consequence worth knowing: a dependency that happens to be *called*
//!    `version` sorts to the top of a `dependencies` map.
//! 4. Everything else by `localeCompare(_, 'en')` -- see
//!    [`collate`](crate::collate).
//!
//! The order of a member can therefore depend on its value: `funding` sits
//! among the scalars when it is a URL string and among the objects when it is
//! `{ "type": .., "url": .. }`. Setting a field to a value of the other kind
//! moves it.
//!
//! Only *inserted* members are positioned. An existing file whose keys are in
//! some other order is left in that order.

use std::path::{Path, PathBuf};

use crate::atomic::write_atomic;
use crate::collate::{self, EnKey, Unsortable};
use crate::json::{Document, JsonError, Node, Object, Style};
use crate::manifest::DepKind;

/// The only lockfile format this module reads or writes.
pub const LOCKFILE_VERSION: u64 = 3;

/// The key of the root project's own entry in `packages`.
pub const ROOT_KEY: &str = "";

/// The keys npm's lockfile writer puts first in every object, in order.
const PREFERRED_KEYS: [&str; 8] = [
    "name",
    "version",
    "lockfileVersion",
    "resolved",
    "integrity",
    "requires",
    "packages",
    "dependencies",
];

// ── Errors ──────────────────────────────────────────────────────────────

/// Why a lockfile could not be read, edited or written.
#[derive(Debug, thiserror::Error)]
pub enum LockError {
    /// The file is not JSON.
    #[error("package-lock.json is not valid JSON: {0}")]
    Json(#[from] JsonError),
    /// The file is JSON, but its top level is not an object.
    #[error("package-lock.json must hold a JSON object")]
    NotAnObject,
    /// No `lockfileVersion` (npm 6 and older wrote none for version 1).
    #[error(
        "package-lock.json has no lockfileVersion (expected 3); regenerate it with npm 9 or newer"
    )]
    MissingLockfileVersion,
    /// A `lockfileVersion` other than 3.
    #[error(
        "unsupported lockfileVersion {found} (expected 3); regenerate with npm 9+, or `npm install --lockfile-version 3` on npm 7/8"
    )]
    UnsupportedLockfileVersion {
        /// The value found, as written in the file.
        found: String,
    },
    /// `packages` is present but is not an object.
    #[error("\"packages\" in package-lock.json must be an object")]
    PackagesNotAnObject,
    /// A value in `packages` is not an object.
    #[error("the package-lock.json entry {key:?} must be an object")]
    EntryNotAnObject {
        /// The entry's key.
        key: String,
    },
    /// A field that must be an object to be edited (a dependency map) holds
    /// something else.
    #[error("{field:?} in a package-lock.json entry must be an object")]
    FieldNotAnObject {
        /// The field's name.
        field: String,
    },
    /// A key that is not a package path an installer may write to.
    #[error(
        "{key:?} is not a valid package-lock.json package key (expected a path ending in node_modules/<name>)"
    )]
    InvalidKey {
        /// The refused key.
        key: String,
    },
    /// An insert under a key that already has an entry.
    #[error("package-lock.json already has an entry {key:?}")]
    EntryExists {
        /// The existing key.
        key: String,
    },
    /// A name whose place in npm's order cannot be proven.
    #[error(transparent)]
    Unsortable(#[from] Unsortable),
    /// The lockfile holds a shape this writer does not model -- a workspace, a
    /// `link` entry, a key that is not a `node_modules` path, or no root
    /// entry. For a lockfile this crate just wrote itself, which is the one
    /// caller that uses this, any of those is a bug rather than user input:
    /// the writer only emits `node_modules` paths under a root entry it writes
    /// first.
    #[error("cannot write this lockfile: {what}")]
    Unsupported {
        /// What was found, named for a reader who has to act on it.
        what: String,
    },
    /// The file could not be read.
    #[error("cannot read {}: {source}", path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },
    /// The file could not be written. The previous file, if any, is intact.
    #[error("cannot write {}: {source}", path.display())]
    Write {
        /// The file.
        path: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },
}

// ── Canonical order ─────────────────────────────────────────────────────

/// A member's place in npm's order. Field order is the comparison.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CanonKey {
    /// `false` (first) for JavaScript array-index keys.
    named: bool,
    /// The numeric value of an array-index key; 0 otherwise.
    index: u32,
    /// Object-valued members come after the rest.
    is_object: bool,
    /// Position in [`PREFERRED_KEYS`], or its length for any other key.
    preferred: usize,
    en: EnKey,
}

fn canon_key(key: &str, is_object: bool) -> Result<CanonKey, Unsortable> {
    let en = collate::en_key(key)?;
    Ok(match collate::array_index(key) {
        Some(index) => CanonKey {
            named: false,
            index,
            is_object: false,
            preferred: 0,
            en,
        },
        None => CanonKey {
            named: true,
            index: 0,
            is_object,
            preferred: PREFERRED_KEYS
                .iter()
                .position(|preferred| *preferred == key)
                .unwrap_or(PREFERRED_KEYS.len()),
            en,
        },
    })
}

/// Where a member `key` belongs among the other members of `object`: in
/// front of the first one that sorts after it. The index counts the members
/// other than `key` itself, which is what [`Object::insert_at`] expects.
fn canonical_position(object: &Object, key: &str, is_object: bool) -> Result<usize, Unsortable> {
    let new_key = canon_key(key, is_object)?;
    let mut index = 0;
    for (existing, value) in object.iter() {
        if existing == key {
            continue;
        }
        if new_key < canon_key(existing, value.is_object())? {
            return Ok(index);
        }
        index += 1;
    }
    Ok(index)
}

/// Sets `key` in `object`: in place when the key exists and the new value is
/// of the same kind (object or not), otherwise at its canonical position.
/// The object is untouched when the position cannot be determined.
fn place(object: &mut Object, key: &str, node: Node) -> Result<(), Unsortable> {
    if let Some(existing) = object.get_mut(key)
        && existing.is_object() == node.is_object()
    {
        *existing = node;
        return Ok(());
    }
    let index = canonical_position(object, key, node.is_object())?;
    object.insert_at(index, key, node);
    Ok(())
}

/// Builds a node from `value` with the keys of every object, at every depth,
/// in npm's canonical order -- what `json-stringify-nice` would emit for it.
/// Arrays keep their order; values are not otherwise changed.
pub fn canonical_node(value: &serde_json::Value) -> Result<Node, Unsortable> {
    use serde_json::Value;
    Ok(match value {
        Value::Object(map) => {
            let mut members = Vec::with_capacity(map.len());
            for (key, item) in map {
                members.push((
                    canon_key(key, item.is_object())?,
                    key,
                    canonical_node(item)?,
                ));
            }
            members.sort_by(|a, b| a.0.cmp(&b.0));
            let mut object = Object::new();
            for (_, key, node) in members {
                object.set(key, node);
            }
            Node::Object(object)
        }
        Value::Array(items) => {
            let mut array = crate::json::Array::new();
            for item in items {
                array.push(canonical_node(item)?);
            }
            Node::Array(array)
        }
        scalar => Node::from_value(scalar),
    })
}

// ── Keys ────────────────────────────────────────────────────────────────

/// The package name a lockfile key installs, or `None` when the key is not a
/// package path an installer may write to.
///
/// A key is a `/`-separated path relative to the project that ends in
/// `node_modules/<name>` or `node_modules/@scope/<name>` (optionally nested,
/// optionally under a workspace directory). Every segment must be an ordinary
/// name: no empty, `.` or `..` segment, no backslash, drive colon or NUL --
/// so joining the key onto the project directory cannot leave the project --
/// and the package name itself may not start with a dot (`.bin`, `.oam`).
///
/// These are the rules of `lockfile_key_package` in `oam_loader::install`,
/// restated here so that what this module agrees to *write* is exactly what
/// the installer agrees to *read*. Keys npm writes for workspaces and `file:`
/// directories (`"packages/app"`, `"local"`) do not pass: they can be read
/// and round-tripped, but not inserted.
pub fn package_name_of_key(key: &str) -> Option<&str> {
    if key.contains(['\\', ':', '\0']) {
        return None;
    }
    let segments: Vec<&str> = key.split('/').collect();
    if segments.iter().any(|s| matches!(*s, "" | "." | "..")) {
        return None;
    }
    let anchor = segments.iter().rposition(|s| *s == "node_modules")?;
    let name_len = match &segments[anchor + 1..] {
        [name] if !name.starts_with(['.', '@']) => name.len(),
        [scope, name] if scope.starts_with('@') && scope.len() > 1 && !name.starts_with('.') => {
            scope.len() + 1 + name.len()
        }
        _ => return None,
    };
    Some(&key[key.len() - name_len..])
}

// ── Entry fields ────────────────────────────────────────────────────────

/// The boolean markers of a lockfile entry. npm writes each only when it is
/// true; an absent flag means false.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flag {
    /// `dev`: reachable only through devDependencies.
    Dev,
    /// `optional`: reachable only through optionalDependencies.
    Optional,
    /// `devOptional`: reachable through both dev and optional edges, and
    /// through no production edge.
    DevOptional,
    /// `extraneous`: present in `packages` but reachable from no edge at all
    /// (npm's writer emits this flag alone, suppressing the others).
    Extraneous,
    /// `peer`: reachable only as a peer dependency.
    Peer,
    /// `hasInstallScript`: the package declares a preinstall, install or
    /// postinstall script.
    HasInstallScript,
    /// `link`: a symlink to a directory in the project (`resolved` is then a
    /// relative path, not a URL).
    Link,
    /// `inBundle`: shipped inside its parent's tarball (bundleDependencies).
    InBundle,
}

impl Flag {
    /// Every flag.
    pub const ALL: [Flag; 8] = [
        Flag::Dev,
        Flag::Optional,
        Flag::DevOptional,
        Flag::Extraneous,
        Flag::Peer,
        Flag::HasInstallScript,
        Flag::Link,
        Flag::InBundle,
    ];

    /// The field name in the lockfile.
    pub fn key(self) -> &'static str {
        match self {
            Flag::Dev => "dev",
            Flag::Optional => "optional",
            Flag::DevOptional => "devOptional",
            Flag::Extraneous => "extraneous",
            Flag::Peer => "peer",
            Flag::HasInstallScript => "hasInstallScript",
            Flag::Link => "link",
            Flag::InBundle => "inBundle",
        }
    }
}

/// A read-only view of one entry of the `packages` map.
#[derive(Debug, Clone, Copy)]
pub struct EntryRef<'a> {
    object: &'a Object,
}

impl<'a> EntryRef<'a> {
    fn text(self, field: &str) -> Option<&'a str> {
        self.object.get(field).and_then(Node::as_str)
    }

    /// Any field, known to this module or not.
    pub fn field(self, name: &str) -> Option<&'a Node> {
        self.object.get(name)
    }

    /// The names of the entry's fields, in file order.
    pub fn field_names(self) -> impl Iterator<Item = &'a str> {
        self.object.keys()
    }

    /// The whole entry as a `serde_json::Value` (a reading view).
    pub fn to_value(self) -> serde_json::Value {
        serde_json::Value::Object(
            self.object
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_value()))
                .collect(),
        )
    }

    /// `name`: written only when it differs from the directory name in the
    /// key (an alias), and on the root entry.
    pub fn name(self) -> Option<&'a str> {
        self.text("name")
    }

    /// `version`.
    pub fn version(self) -> Option<&'a str> {
        self.text("version")
    }

    /// `resolved`: the tarball URL, or a relative path for a link.
    pub fn resolved(self) -> Option<&'a str> {
        self.text("resolved")
    }

    /// `integrity`: the SRI string.
    pub fn integrity(self) -> Option<&'a str> {
        self.text("integrity")
    }

    /// `license`, when it is a string (npm reduces `{type, url}` to the type
    /// on write; older files may hold other shapes -- see [`Self::field`]).
    pub fn license(self) -> Option<&'a str> {
        self.text("license")
    }

    /// `deprecated`: the deprecation message.
    pub fn deprecated(self) -> Option<&'a str> {
        self.text("deprecated")
    }

    /// Whether a flag is set (present and `true`).
    pub fn flag(self, flag: Flag) -> bool {
        self.object.get(flag.key()).and_then(Node::as_bool) == Some(true)
    }

    /// `bin`: the executables map.
    pub fn bin(self) -> Option<&'a Node> {
        self.field("bin")
    }

    /// `engines`, verbatim.
    pub fn engines(self) -> Option<&'a Node> {
        self.field("engines")
    }

    /// `os`: the `process.platform` list.
    pub fn os(self) -> Option<&'a Node> {
        self.field("os")
    }

    /// `cpu`: the `process.arch` list.
    pub fn cpu(self) -> Option<&'a Node> {
        self.field("cpu")
    }

    /// `libc`: the C library list (`glibc`, `musl`).
    pub fn libc(self) -> Option<&'a Node> {
        self.field("libc")
    }

    /// `funding`, verbatim: a string, an object or an array of either.
    pub fn funding(self) -> Option<&'a Node> {
        self.field("funding")
    }

    /// `peerDependenciesMeta`, verbatim.
    pub fn peer_dependencies_meta(self) -> Option<&'a Node> {
        self.field("peerDependenciesMeta")
    }

    /// The members of a dependency map, in file order. Empty when the map is
    /// absent or is not an object. A range is whatever the file holds --
    /// normally a string.
    pub fn deps(self, kind: DepKind) -> impl Iterator<Item = (&'a str, &'a Node)> {
        self.object
            .get(kind.key())
            .and_then(Node::as_object)
            .into_iter()
            .flat_map(Object::iter)
    }

    /// The range one dependency map gives for `name`, when it is a string.
    pub fn dep(self, kind: DepKind, name: &str) -> Option<&'a str> {
        self.object
            .get(kind.key())
            .and_then(Node::as_object)
            .and_then(|map| map.get(name))
            .and_then(Node::as_str)
    }
}

/// A mutable view of one entry of the `packages` map.
///
/// Every setter that adds a field puts it at its canonical position; a
/// setter that changes a field leaves it where it is. A setter whose value
/// equals what the file already holds changes nothing, not even the token's
/// spelling.
#[derive(Debug)]
pub struct EntryMut<'a> {
    object: &'a mut Object,
}

impl EntryMut<'_> {
    /// A read-only view of the same entry.
    pub fn view(&self) -> EntryRef<'_> {
        EntryRef {
            object: self.object,
        }
    }

    /// Sets a string field, or removes it with `None`.
    pub fn set_text(&mut self, field: &str, value: Option<&str>) -> Result<(), LockError> {
        match value {
            Some(text) if self.object.get(field).and_then(Node::as_str) == Some(text) => Ok(()),
            Some(text) => Ok(place(self.object, field, Node::string(text))?),
            None => {
                self.object.remove(field);
                Ok(())
            }
        }
    }

    /// Sets or removes `name`.
    pub fn set_name(&mut self, value: Option<&str>) -> Result<(), LockError> {
        self.set_text("name", value)
    }

    /// Sets or removes `version`.
    pub fn set_version(&mut self, value: Option<&str>) -> Result<(), LockError> {
        self.set_text("version", value)
    }

    /// Sets or removes `resolved`.
    pub fn set_resolved(&mut self, value: Option<&str>) -> Result<(), LockError> {
        self.set_text("resolved", value)
    }

    /// Sets or removes `integrity`.
    pub fn set_integrity(&mut self, value: Option<&str>) -> Result<(), LockError> {
        self.set_text("integrity", value)
    }

    /// Sets or removes `license`.
    pub fn set_license(&mut self, value: Option<&str>) -> Result<(), LockError> {
        self.set_text("license", value)
    }

    /// Sets or removes `deprecated`.
    pub fn set_deprecated(&mut self, value: Option<&str>) -> Result<(), LockError> {
        self.set_text("deprecated", value)
    }

    /// Sets a flag. `true` writes `"<flag>": true`; `false` removes the
    /// field, because npm never writes a false flag.
    pub fn set_flag(&mut self, flag: Flag, on: bool) -> Result<(), LockError> {
        if !on {
            self.object.remove(flag.key());
            return Ok(());
        }
        if self.view().flag(flag) {
            return Ok(());
        }
        Ok(place(self.object, flag.key(), Node::Bool(true))?)
    }

    /// Sets any field to `value`, verbatim, with the keys of any object
    /// inside it in canonical order. This is the passthrough for `bin`,
    /// `engines`, `os`, `cpu`, `libc`, `funding`, `peerDependenciesMeta`,
    /// whole dependency maps, and fields this module has no name for.
    pub fn set_field(&mut self, field: &str, value: &serde_json::Value) -> Result<(), LockError> {
        if self.object.get(field).map(Node::to_value).as_ref() == Some(value) {
            return Ok(());
        }
        let node = canonical_node(value)?;
        Ok(place(self.object, field, node)?)
    }

    /// Sets a field from a package's manifest the way npm's lockfile writer
    /// copies it (`metaFieldFromPkg` in arborist's `shrinkwrap.js`): a falsy
    /// value (`null`, `false`, `0`, `""`) or an empty object or array is not
    /// written -- the field is removed instead -- and a `license` object
    /// with a `type` is reduced to that type. Anything else is
    /// [`Self::set_field`].
    pub fn set_meta(&mut self, field: &str, value: &serde_json::Value) -> Result<(), LockError> {
        use serde_json::Value;
        let skipped = match value {
            Value::Null | Value::Bool(false) => true,
            Value::Number(n) => n.as_f64() == Some(0.0),
            Value::String(s) => s.is_empty(),
            Value::Array(items) => items.is_empty(),
            Value::Object(map) => map.is_empty(),
            Value::Bool(true) => false,
        };
        if skipped {
            self.object.remove(field);
            return Ok(());
        }
        if field == "license"
            && let Some(kind) = value.get("type").filter(|kind| js_truthy(kind))
        {
            return self.set_field(field, kind);
        }
        self.set_field(field, value)
    }

    /// Removes a field. Returns whether it was present.
    pub fn remove_field(&mut self, field: &str) -> bool {
        self.object.remove(field).is_some()
    }

    /// Sets one dependency's range in a dependency map, creating the map if
    /// the entry has none. Nothing changes if the name cannot be sorted.
    pub fn set_dep(&mut self, kind: DepKind, name: &str, range: &str) -> Result<(), LockError> {
        let field = kind.key();
        match self.object.get_mut(field) {
            Some(Node::Object(map)) => {
                if map.get(name).and_then(Node::as_str) == Some(range) {
                    return Ok(());
                }
                Ok(place(map, name, Node::string(range))?)
            }
            Some(_) => Err(LockError::FieldNotAnObject {
                field: field.to_string(),
            }),
            None => {
                // The only way placing into an empty map can fail; checked
                // before the map is created so a failure leaves no trace.
                collate::en_key(name)?;
                let mut map = Object::new();
                map.set(name, Node::string(range));
                Ok(place(self.object, field, Node::Object(map))?)
            }
        }
    }

    /// Removes one dependency from a dependency map, and the map itself if
    /// that empties it (npm writes no empty maps). Returns whether the name
    /// was present.
    pub fn remove_dep(&mut self, kind: DepKind, name: &str) -> Result<bool, LockError> {
        let field = kind.key();
        let (removed, now_empty) = match self.object.get_mut(field) {
            Some(Node::Object(map)) => (map.remove(name).is_some(), map.is_empty()),
            Some(_) => {
                return Err(LockError::FieldNotAnObject {
                    field: field.to_string(),
                });
            }
            None => return Ok(false),
        };
        if removed && now_empty {
            self.object.remove(field);
        }
        Ok(removed)
    }
}

/// JavaScript truthiness of a JSON value.
fn js_truthy(value: &serde_json::Value) -> bool {
    use serde_json::Value;
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

// ── The document ────────────────────────────────────────────────────────

/// A `package-lock.json` held losslessly.
#[derive(Debug, Clone)]
pub struct LockDoc {
    doc: Document,
}

impl LockDoc {
    /// Parses a lockfile. Only lockfileVersion 3 is accepted; the shape of
    /// `packages` is checked (an object of objects) and nothing else is --
    /// unknown fields are kept, not judged.
    pub fn parse(bytes: &[u8]) -> Result<LockDoc, LockError> {
        let doc = Document::parse(bytes)?;
        let top = doc.root().as_object().ok_or(LockError::NotAnObject)?;
        match top.get("lockfileVersion") {
            None => return Err(LockError::MissingLockfileVersion),
            Some(Node::Number(n)) if n.as_f64() == Some(LOCKFILE_VERSION as f64) => {}
            Some(other) => {
                return Err(LockError::UnsupportedLockfileVersion {
                    found: other.to_value().to_string(),
                });
            }
        }
        match top.get("packages") {
            None => {}
            Some(Node::Object(packages)) => {
                if let Some((key, _)) = packages.iter().find(|(_, entry)| !entry.is_object()) {
                    return Err(LockError::EntryNotAnObject {
                        key: key.to_string(),
                    });
                }
            }
            Some(_) => return Err(LockError::PackagesNotAnObject),
        }
        Ok(LockDoc { doc })
    }

    /// Reads and parses the lockfile at `path`.
    pub fn read(path: &Path) -> Result<LockDoc, LockError> {
        let bytes = std::fs::read(path).map_err(|source| LockError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        LockDoc::parse(&bytes)
    }

    /// An empty version-3 lockfile, to be written in `style`:
    /// `lockfileVersion`, `requires` and an empty `packages`.
    pub fn new(style: Style) -> LockDoc {
        let mut top = Object::new();
        top.set("lockfileVersion", Node::unsigned(LOCKFILE_VERSION));
        top.set("requires", Node::Bool(true));
        top.set("packages", Node::Object(Object::new()));
        LockDoc {
            doc: Document::new(Node::Object(top), style),
        }
    }

    /// The file's bytes. For a parsed, unedited lockfile: its input.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.doc.to_bytes()
    }

    /// Writes the lockfile to `path` atomically (see
    /// [`atomic`](crate::atomic)).
    pub fn write_atomic(&self, path: &Path) -> Result<(), LockError> {
        write_atomic(path, &self.to_bytes()).map_err(|source| LockError::Write {
            path: path.to_path_buf(),
            source,
        })
    }

    /// The formatting the file was written in.
    pub fn style(&self) -> &Style {
        self.doc.style()
    }

    /// The underlying document, for reading anything this module has no
    /// accessor for.
    pub fn document(&self) -> &Document {
        &self.doc
    }

    fn top(&self) -> Option<&Object> {
        self.doc.root().as_object()
    }

    fn top_mut(&mut self) -> Result<&mut Object, LockError> {
        self.doc
            .root_mut()
            .as_object_mut()
            .ok_or(LockError::NotAnObject)
    }

    fn packages(&self) -> Option<&Object> {
        self.top()?.get("packages")?.as_object()
    }

    fn packages_mut(&mut self) -> Result<&mut Object, LockError> {
        let top = self.top_mut()?;
        if !top.contains_key("packages") {
            place(top, "packages", Node::Object(Object::new()))?;
        }
        top.get_mut("packages")
            .and_then(Node::as_object_mut)
            .ok_or(LockError::PackagesNotAnObject)
    }

    // ── Top level ───────────────────────────────────────────────────────

    /// The top-level `name`.
    pub fn name(&self) -> Option<&str> {
        self.top()?.get("name")?.as_str()
    }

    /// The top-level `version`.
    pub fn version(&self) -> Option<&str> {
        self.top()?.get("version")?.as_str()
    }

    fn set_top_text(&mut self, field: &str, value: Option<&str>) -> Result<(), LockError> {
        EntryMut {
            object: self.top_mut()?,
        }
        .set_text(field, value)
    }

    /// Brings the lockfile's two copies of the project's identity in line
    /// with `package.json`, as npm writes them:
    ///
    /// * top-level `name` is the manifest's name, or the project directory's
    ///   name when the manifest has none; top-level `version` is the
    ///   manifest's version, absent when the manifest has none;
    /// * the root entry (`packages[""]`) carries the manifest's `name` and
    ///   `version` exactly when the manifest does.
    ///
    /// Values that already match are not rewritten.
    pub fn sync_root_identity(
        &mut self,
        manifest_name: Option<&str>,
        manifest_version: Option<&str>,
        directory_name: &str,
    ) -> Result<(), LockError> {
        // Validate everything that can fail before the first write: the
        // only failure below is an unsortable key already in the file.
        if let Some(top) = self.top() {
            for (key, value) in top.iter() {
                canon_key(key, value.is_object())?;
            }
        }
        match self.root() {
            Some(root) => {
                for name in root.field_names() {
                    collate::en_key(name)?;
                }
            }
            // The root entry will be created, and placed among these.
            None => {
                for key in self.keys() {
                    collate::en_key(key)?;
                }
            }
        }
        self.set_top_text("name", Some(manifest_name.unwrap_or(directory_name)))?;
        self.set_top_text("version", manifest_version)?;
        let mut root = self.root_mut()?;
        root.set_name(manifest_name)?;
        root.set_version(manifest_version)
    }

    // ── Entries ─────────────────────────────────────────────────────────

    /// Number of entries in `packages`, the root entry included.
    pub fn len(&self) -> usize {
        self.packages().map_or(0, Object::len)
    }

    /// Whether `packages` is absent or empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The keys of `packages`, in file order (the root entry's `""` first in
    /// any file npm wrote).
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.packages().into_iter().flat_map(Object::keys)
    }

    /// Every entry with its key, in file order.
    pub fn entries(&self) -> impl Iterator<Item = (&str, EntryRef<'_>)> {
        self.packages()
            .into_iter()
            .flat_map(Object::iter)
            .filter_map(|(key, value)| {
                Some((
                    key,
                    EntryRef {
                        object: value.as_object()?,
                    },
                ))
            })
    }

    /// Whether `packages` has an entry under `key`.
    pub fn contains(&self, key: &str) -> bool {
        self.packages().is_some_and(|p| p.contains_key(key))
    }

    /// The entry under `key`.
    pub fn get(&self, key: &str) -> Option<EntryRef<'_>> {
        let object = self.packages()?.get(key)?.as_object()?;
        Some(EntryRef { object })
    }

    /// The entry under `key`, for editing. Any existing entry can be edited,
    /// including ones under keys [`Self::insert`] would refuse.
    pub fn get_mut(&mut self, key: &str) -> Option<EntryMut<'_>> {
        let object = self
            .doc
            .root_mut()
            .as_object_mut()?
            .get_mut("packages")?
            .as_object_mut()?
            .get_mut(key)?
            .as_object_mut()?;
        Some(EntryMut { object })
    }

    /// The root project's entry, `packages[""]`.
    pub fn root(&self) -> Option<EntryRef<'_>> {
        self.get(ROOT_KEY)
    }

    /// The root project's entry for editing, created (first in `packages`)
    /// if the file has none.
    pub fn root_mut(&mut self) -> Result<EntryMut<'_>, LockError> {
        self.entry_mut_or_insert(ROOT_KEY)
    }

    fn entry_mut_or_insert(&mut self, key: &str) -> Result<EntryMut<'_>, LockError> {
        let packages = self.packages_mut()?;
        if !packages.contains_key(key) {
            let index = canonical_position(packages, key, true)?;
            packages.insert_at(index, key, Node::Object(Object::new()));
        }
        match packages.get_mut(key) {
            Some(Node::Object(object)) => Ok(EntryMut { object }),
            _ => Err(LockError::EntryNotAnObject {
                key: key.to_string(),
            }),
        }
    }

    fn check_insertable(&self, key: &str) -> Result<(), LockError> {
        if package_name_of_key(key).is_none() {
            return Err(LockError::InvalidKey {
                key: key.to_string(),
            });
        }
        if self.contains(key) {
            return Err(LockError::EntryExists {
                key: key.to_string(),
            });
        }
        Ok(())
    }

    /// The key rule [`Self::set_value`] enforces: the root key, or a package
    /// path, and -- unlike [`Self::check_insertable`] -- an entry may already
    /// be there, because `set_value` replaces.
    fn check_settable(&self, key: &str) -> Result<(), LockError> {
        if key.is_empty() {
            return Ok(()); // the root entry, `packages[""]`
        }
        if package_name_of_key(key).is_none() {
            return Err(LockError::InvalidKey {
                key: key.to_string(),
            });
        }
        Ok(())
    }

    /// Adds an empty entry under `key`, at the key's canonical position in
    /// `packages`, and returns it for filling in.
    ///
    /// The key must be a package path ([`package_name_of_key`]) and must not
    /// already have an entry.
    pub fn insert(&mut self, key: &str) -> Result<EntryMut<'_>, LockError> {
        self.check_insertable(key)?;
        self.entry_mut_or_insert(key)
    }

    /// Adds an entry under `key` holding the fields of `entry`, with keys in
    /// canonical order at every depth. `entry` must be a JSON object. Same
    /// key rules as [`Self::insert`]; nothing is added on any error.
    pub fn insert_value(
        &mut self,
        key: &str,
        entry: &serde_json::Value,
    ) -> Result<EntryMut<'_>, LockError> {
        self.check_insertable(key)?;
        if !entry.is_object() {
            return Err(LockError::EntryNotAnObject {
                key: key.to_string(),
            });
        }
        let node = canonical_node(entry)?;
        let packages = self.packages_mut()?;
        let index = canonical_position(packages, key, true)?;
        packages.insert_at(index, key, node);
        self.entry_mut_or_insert(key)
    }

    /// Writes `entry` under `key`, replacing any entry already there, with
    /// keys in canonical order at every depth.
    ///
    /// This is the write the package commands need, and it is deliberately
    /// more permissive than [`Self::insert_value`] in the two ways a
    /// read-modify-write of a whole lockfile needs:
    ///
    /// * `key` may be the ROOT key (`""`), which [`Self::insert_value`]
    ///   refuses -- the root is not a `node_modules/<name>` path, and the
    ///   `insert`-family's key rule is about package entries. The root is
    ///   placed first, where npm writes it.
    /// * An entry already under `key` is REPLACED rather than refused. Every
    ///   rewrite of a lockfile starts from the lockfile it read, so the keys
    ///   it writes are almost always already present; requiring a caller to
    ///   delete them first would just move the same work into the caller and
    ///   invite a window where the lockfile is half-edited.
    ///
    /// `entry` must be a JSON object, and the key must be one the lockfile
    /// can hold. Nothing is written on any error.
    pub fn set_value(&mut self, key: &str, entry: &serde_json::Value) -> Result<(), LockError> {
        // `check_settable`, not `check_insertable`: this method replaces, so
        // an existing entry is fine, and the root key is a legal target.
        self.check_settable(key)?;
        if !entry.is_object() {
            return Err(LockError::EntryNotAnObject {
                key: key.to_string(),
            });
        }
        let node = canonical_node(entry)?;
        let packages = self.packages_mut()?;
        let index = canonical_position(packages, key, true)?;
        // `insert_at` removes any member already under `key` first, so this
        // is the replace.
        packages.insert_at(index, key, node);
        Ok(())
    }

    /// Removes the entry under `key`. Returns whether there was one.
    pub fn remove(&mut self, key: &str) -> bool {
        self.doc
            .root_mut()
            .as_object_mut()
            .and_then(|top| top.get_mut("packages"))
            .and_then(Node::as_object_mut)
            .is_some_and(|packages| packages.remove(key).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SMALL: &str = r#"{
  "name": "demo",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "demo",
      "version": "1.0.0",
      "dependencies": {
        "ms": "2.1.3"
      }
    },
    "node_modules/ms": {
      "version": "2.1.3",
      "resolved": "https://registry.npmjs.org/ms/-/ms-2.1.3.tgz",
      "integrity": "sha512-6FlzubTLZG3J2a/NVCAleEhjzq5oxgHyaCU9yYXvcLsvoVaHJq/s5xXI6/XXP6tz7R9xAOtHnSO/tXtF3WRTlA==",
      "license": "MIT"
    }
  }
}
"#;

    fn small() -> LockDoc {
        LockDoc::parse(SMALL.as_bytes()).unwrap()
    }

    fn text(lock: &LockDoc) -> String {
        String::from_utf8(lock.to_bytes()).unwrap()
    }

    #[test]
    fn only_lockfile_version_3_is_accepted() {
        let parse = |text: &str| LockDoc::parse(text.as_bytes());
        assert!(parse(r#"{"lockfileVersion": 3}"#).is_ok());
        // 3.0 is the number 3 to npm's JSON.parse, too.
        assert!(parse(r#"{"lockfileVersion": 3.0, "packages": {}}"#).is_ok());
        for (text, found) in [
            (r#"{"lockfileVersion": 1}"#, "1"),
            (r#"{"lockfileVersion": 2, "packages": {}}"#, "2"),
            (r#"{"lockfileVersion": 4}"#, "4"),
            (r#"{"lockfileVersion": 3.5}"#, "3.5"),
            (r#"{"lockfileVersion": "3"}"#, "\"3\""),
            (r#"{"lockfileVersion": null}"#, "null"),
        ] {
            match parse(text) {
                Err(LockError::UnsupportedLockfileVersion { found: got }) => assert_eq!(got, found),
                other => panic!("{text}: {other:?}"),
            }
        }
        assert!(matches!(
            parse(r#"{"packages": {}}"#),
            Err(LockError::MissingLockfileVersion)
        ));
        assert_eq!(
            parse(r#"{"lockfileVersion": 2}"#).unwrap_err().to_string(),
            "unsupported lockfileVersion 2 (expected 3); regenerate with npm 9+, or `npm install --lockfile-version 3` on npm 7/8"
        );
    }

    #[test]
    fn a_misshapen_file_is_a_named_error() {
        let parse = |text: &str| LockDoc::parse(text.as_bytes());
        assert!(matches!(parse("[]"), Err(LockError::NotAnObject)));
        assert!(matches!(parse("3"), Err(LockError::NotAnObject)));
        assert!(matches!(parse("{"), Err(LockError::Json(_))));
        assert!(matches!(
            parse(r#"{"lockfileVersion": 3, "packages": []}"#),
            Err(LockError::PackagesNotAnObject)
        ));
        match parse(r#"{"lockfileVersion": 3, "packages": {"": {}, "node_modules/a": "1.0.0"}}"#) {
            Err(LockError::EntryNotAnObject { key }) => assert_eq!(key, "node_modules/a"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            parse("{\n  \"a\": 1,\n  \"a\": 2\n}")
                .unwrap_err()
                .to_string(),
            "package-lock.json is not valid JSON: duplicate key \"a\" in one object at line 3, column 3"
        );
    }

    // Restated from oam_loader::install: the two must agree.
    #[test]
    fn package_keys_are_only_package_paths() {
        assert_eq!(package_name_of_key("node_modules/foo"), Some("foo"));
        assert_eq!(
            package_name_of_key("node_modules/@scope/bar"),
            Some("@scope/bar")
        );
        assert_eq!(
            package_name_of_key("node_modules/react/node_modules/scheduler"),
            Some("scheduler")
        );
        assert_eq!(
            package_name_of_key("packages/app/node_modules/@scope/bar"),
            Some("@scope/bar")
        );
        for refused in [
            "",
            "foo",
            "packages/app",
            "../node_modules/foo",
            "node_modules/../../foo",
            "node_modules/foo/../../../bar",
            "/node_modules/foo",
            "node_modules//foo",
            "node_modules/foo/",
            "node_modules/.bin",
            "node_modules/@scope",
            "node_modules/@/foo",
            "node_modules/@scope/.hidden",
            "node_modules/foo/bar",
            "node_modules\\foo",
            "C:/node_modules/foo",
            "node_modules/foo\0",
            // The last "node_modules" segment anchors; nothing follows it.
            "node_modules/node_modules",
        ] {
            assert_eq!(package_name_of_key(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn insert_refuses_bad_and_taken_keys_and_changes_nothing() {
        let mut lock = small();
        for key in [
            "",
            "local",
            "node_modules/.bin",
            "node_modules/../x",
            "C:/node_modules/a",
        ] {
            assert!(
                matches!(lock.insert(key), Err(LockError::InvalidKey { key: k }) if k == key),
                "{key:?}"
            );
            assert!(matches!(
                lock.insert_value(key, &json!({})),
                Err(LockError::InvalidKey { .. })
            ));
        }
        assert!(matches!(
            lock.insert("node_modules/ms"),
            Err(LockError::EntryExists { key }) if key == "node_modules/ms"
        ));
        assert!(matches!(
            lock.insert_value("node_modules/a", &json!("1.0.0")),
            Err(LockError::EntryNotAnObject { .. })
        ));
        // Not ASCII: no proven place in the order.
        assert!(matches!(
            lock.insert("node_modules/caf\u{e9}"),
            Err(LockError::Unsortable(_))
        ));
        assert!(matches!(
            lock.insert_value("node_modules/a", &json!({"engines": {"n\u{f8}de": "1"}})),
            Err(LockError::Unsortable(_))
        ));
        assert_eq!(text(&lock), SMALL);
    }

    /// `set_value` is the write a package command uses: it accepts the ROOT
    /// key (which `insert_value` refuses -- the root is not a
    /// `node_modules/<name>` path) and REPLACES an entry already there (which
    /// `insert_value` refuses -- every lockfile rewrite starts from the file
    /// it just read, so its keys are almost always present). The two of those
    /// together are why a whole-lockfile write cannot go through `insert`:
    /// with `insert_value`, `write_lockfile_from_tree` would fail on the root
    /// AND on every surviving package.
    #[test]
    fn set_value_writes_the_root_and_replaces() {
        let mut lock = LockDoc::new(Style::npm_default());

        // The root key: refused by insert_value, accepted here, and placed
        // first -- npm writes the root before any package entry.
        assert!(matches!(
            lock.insert_value("", &json!({"name": "x"})),
            Err(LockError::InvalidKey { .. })
        ));
        lock.set_value("", &json!({"name": "x", "version": "1.0.0"}))
            .expect("the root is settable");
        assert_eq!(lock.keys().next(), Some(""));
        assert_eq!(lock.root().and_then(|r| r.name()), Some("x"));

        // A package entry, then a replace of it: no `EntryExists` refusal.
        lock.set_value("node_modules/ms", &json!({"version": "2.1.2"}))
            .expect("a new package entry");
        lock.set_value("node_modules/ms", &json!({"version": "2.1.3"}))
            .expect("an existing entry is replaced, not refused");
        assert_eq!(
            lock.get("node_modules/ms").and_then(|e| e.version()),
            Some("2.1.3")
        );

        // The strict refusals still stand, so this is not a hole in the key
        // rule -- only the root and the already-there case are relaxed.
        assert!(matches!(
            lock.set_value("local", &json!({})),
            Err(LockError::InvalidKey { .. })
        ));
        assert!(matches!(
            lock.set_value("node_modules/a", &json!("1.0.0")),
            Err(LockError::EntryNotAnObject { .. })
        ));
        // A non-ASCII key has no proven place in the order.
        assert!(matches!(
            lock.set_value("node_modules/caf\u{e9}", &json!({})),
            Err(LockError::Unsortable(_))
        ));
    }

    #[test]
    fn typed_getters_read_an_entry() {
        let lock = LockDoc::parse(
            br#"{"lockfileVersion": 3, "packages": {"node_modules/x": {
                "name": "real", "version": "1.2.3", "resolved": "https://r/x.tgz",
                "integrity": "sha512-abc", "dev": true, "optional": false, "peer": "yes",
                "hasInstallScript": true, "license": "MIT", "deprecated": "use y",
                "os": ["darwin"], "cpu": ["arm64"], "libc": ["musl"],
                "dependencies": {"a": "^1", "b": 2}, "bin": {"x": "cli.js"},
                "engines": {"node": ">= 4.11"}, "funding": ["https://f"],
                "peerDependenciesMeta": {"p": {"optional": true}}, "futureField": [1]
            }}}"#,
        )
        .unwrap();
        let entry = lock.get("node_modules/x").unwrap();
        assert_eq!(entry.name(), Some("real"));
        assert_eq!(entry.version(), Some("1.2.3"));
        assert_eq!(entry.resolved(), Some("https://r/x.tgz"));
        assert_eq!(entry.integrity(), Some("sha512-abc"));
        assert_eq!(entry.license(), Some("MIT"));
        assert_eq!(entry.deprecated(), Some("use y"));
        // A flag is set only by a literal `true`.
        let set: Vec<Flag> = Flag::ALL.into_iter().filter(|f| entry.flag(*f)).collect();
        assert_eq!(set, [Flag::Dev, Flag::HasInstallScript]);
        assert_eq!(entry.os().unwrap().to_value(), json!(["darwin"]));
        assert_eq!(entry.cpu().unwrap().to_value(), json!(["arm64"]));
        assert_eq!(entry.libc().unwrap().to_value(), json!(["musl"]));
        assert_eq!(entry.bin().unwrap().to_value(), json!({"x": "cli.js"}));
        assert_eq!(
            entry.engines().unwrap().to_value(),
            json!({"node": ">= 4.11"})
        );
        assert_eq!(entry.funding().unwrap().to_value(), json!(["https://f"]));
        assert_eq!(
            entry.peer_dependencies_meta().unwrap().to_value(),
            json!({"p": {"optional": true}})
        );
        assert_eq!(entry.field("futureField").unwrap().to_value(), json!([1]));
        assert_eq!(entry.dep(DepKind::Prod, "a"), Some("^1"));
        // A non-string range is visible to `deps`, and not a string to `dep`.
        assert_eq!(entry.dep(DepKind::Prod, "b"), None);
        assert_eq!(
            entry
                .deps(DepKind::Prod)
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(entry.deps(DepKind::Peer).count(), 0);
        assert_eq!(entry.field_names().count(), 19);
        assert_eq!(entry.to_value()["engines"]["node"], ">= 4.11");
        assert!(lock.root().is_none());
        assert_eq!((lock.len(), lock.is_empty()), (1, false));
        assert_eq!(lock.keys().collect::<Vec<_>>(), ["node_modules/x"]);
    }

    // One changed token; every other byte of the file is the input's.
    #[test]
    fn an_edit_touches_only_what_it_names() {
        let mut lock = small();
        lock.get_mut("node_modules/ms")
            .unwrap()
            .set_version(Some("2.1.4"))
            .unwrap();
        assert_eq!(
            text(&lock),
            SMALL.replace(
                "\"version\": \"2.1.3\",\n      \"resolved\"",
                "\"version\": \"2.1.4\",\n      \"resolved\""
            )
        );
    }

    // Setting what is already there is not an edit -- not even of an escape.
    #[test]
    fn setting_an_equal_value_changes_nothing() {
        let source = SMALL.replace("\"MIT\"", "\"\\u004dIT\"");
        let mut lock = LockDoc::parse(source.as_bytes()).unwrap();
        let mut entry = lock.get_mut("node_modules/ms").unwrap();
        entry.set_license(Some("MIT")).unwrap();
        entry.set_version(Some("2.1.3")).unwrap();
        entry.set_field("license", &json!("MIT")).unwrap();
        entry.set_flag(Flag::Dev, false).unwrap();
        let mut root = lock.root_mut().unwrap();
        root.set_dep(DepKind::Prod, "ms", "2.1.3").unwrap();
        root.set_field("dependencies", &json!({"ms": "2.1.3"}))
            .unwrap();
        assert!(!root.remove_dep(DepKind::Prod, "absent").unwrap());
        assert!(!root.remove_dep(DepKind::Dev, "ms").unwrap());
        lock.sync_root_identity(Some("demo"), Some("1.0.0"), "ignored")
            .unwrap();
        assert_eq!(text(&lock), source);
    }

    #[test]
    fn new_fields_land_in_npm_order() {
        let mut lock = small();
        let mut entry = lock.insert("node_modules/@scope/pkg").unwrap();
        // Deliberately not in output order.
        entry
            .set_field("engines", &json!({"npm": ">=6", "node": ">= 4.11"}))
            .unwrap();
        entry.set_flag(Flag::Optional, true).unwrap();
        entry.set_field("os", &json!(["linux"])).unwrap();
        entry.set_dep(DepKind::Peer, "react", ">=16").unwrap();
        entry.set_license(Some("ISC")).unwrap();
        entry.set_integrity(Some("sha512-zzz")).unwrap();
        entry.set_field("bin", &json!({"pkg": "cli.js"})).unwrap();
        entry.set_dep(DepKind::Prod, "ms", "^2").unwrap();
        entry.set_dep(DepKind::Prod, "Abc", "1").unwrap();
        entry.set_dep(DepKind::Prod, "abc", "1").unwrap();
        entry.set_dep(DepKind::Prod, "version", "*").unwrap();
        entry.set_dep(DepKind::Prod, "10", "*").unwrap();
        entry.set_dep(DepKind::Prod, "7", "*").unwrap();
        entry.set_flag(Flag::Dev, true).unwrap();
        entry.set_flag(Flag::HasInstallScript, true).unwrap();
        entry.set_resolved(Some("https://r/pkg.tgz")).unwrap();
        entry.set_version(Some("1.0.0")).unwrap();
        entry.set_field("cpu", &json!(["x64"])).unwrap();
        entry.set_field("funding", &json!("https://fund")).unwrap();
        let expected_entry = r#"    "node_modules/@scope/pkg": {
      "version": "1.0.0",
      "resolved": "https://r/pkg.tgz",
      "integrity": "sha512-zzz",
      "cpu": [
        "x64"
      ],
      "dev": true,
      "funding": "https://fund",
      "hasInstallScript": true,
      "license": "ISC",
      "optional": true,
      "os": [
        "linux"
      ],
      "dependencies": {
        "7": "*",
        "10": "*",
        "version": "*",
        "abc": "1",
        "Abc": "1",
        "ms": "^2"
      },
      "bin": {
        "pkg": "cli.js"
      },
      "engines": {
        "node": ">= 4.11",
        "npm": ">=6"
      },
      "peerDependencies": {
        "react": ">=16"
      }
    },
    "node_modules/ms": {"#;
        // `@` sorts before letters: the new entry goes between the root and
        // node_modules/ms.
        assert_eq!(
            text(&lock),
            SMALL.replace("    \"node_modules/ms\": {", expected_entry)
        );
    }

    // `funding` is a scalar field as a string and an object field as an
    // object; changing its kind moves it, as npm would write it.
    #[test]
    fn a_field_moves_when_its_kind_changes() {
        let mut lock = small();
        let mut entry = lock.get_mut("node_modules/ms").unwrap();
        entry.set_field("funding", &json!("https://fund")).unwrap();
        entry.set_field("bin", &json!({"ms": "cli.js"})).unwrap();
        assert_eq!(
            entry.view().field_names().collect::<Vec<_>>(),
            [
                "version",
                "resolved",
                "integrity",
                "funding",
                "license",
                "bin"
            ]
        );
        entry
            .set_field("funding", &json!({"url": "https://fund", "type": "x"}))
            .unwrap();
        assert_eq!(
            entry.view().field_names().collect::<Vec<_>>(),
            [
                "version",
                "resolved",
                "integrity",
                "license",
                "bin",
                "funding"
            ]
        );
        assert_eq!(
            entry.view().funding().unwrap().to_value().to_string(),
            r#"{"type":"x","url":"https://fund"}"#
        );
        // Same kind again: replaced where it stands.
        entry.set_field("funding", &json!({"url": "u"})).unwrap();
        assert_eq!(entry.view().field_names().last(), Some("funding"));
    }

    #[test]
    fn flags_are_written_true_or_not_at_all() {
        let mut lock = small();
        let mut entry = lock.get_mut("node_modules/ms").unwrap();
        for flag in Flag::ALL {
            entry.set_flag(flag, true).unwrap();
            assert!(entry.view().flag(flag));
        }
        assert_eq!(
            entry.view().field_names().collect::<Vec<_>>(),
            [
                "version",
                "resolved",
                "integrity",
                "dev",
                "devOptional",
                "extraneous",
                "hasInstallScript",
                "inBundle",
                "license",
                "link",
                "optional",
                "peer"
            ]
        );
        for flag in Flag::ALL {
            entry.set_flag(flag, false).unwrap();
            assert!(!entry.view().flag(flag));
        }
        assert_eq!(text(&lock), SMALL);
        // A literal `false` in a file reads as unset, and setting it true
        // replaces it in place.
        let mut lock = LockDoc::parse(
            br#"{"lockfileVersion": 3, "packages": {"node_modules/a": {"peer": false, "version": "1"}}}"#,
        )
        .unwrap();
        let mut entry = lock.get_mut("node_modules/a").unwrap();
        assert!(!entry.view().flag(Flag::Peer));
        entry.set_flag(Flag::Peer, true).unwrap();
        assert_eq!(
            text(&lock),
            r#"{"lockfileVersion": 3, "packages": {"node_modules/a": {"peer": true, "version": "1"}}}"#
        );
    }

    #[test]
    fn set_meta_follows_npm_and_skips_empty_values() {
        let mut lock = small();
        let mut entry = lock.get_mut("node_modules/ms").unwrap();
        for empty in [
            json!(null),
            json!(false),
            json!(0),
            json!(""),
            json!({}),
            json!([]),
        ] {
            entry.set_meta("engines", &empty).unwrap();
            assert!(entry.view().engines().is_none(), "{empty}");
        }
        entry.set_meta("engines", &json!({"node": ">=10"})).unwrap();
        assert_eq!(
            entry.view().engines().unwrap().to_value(),
            json!({"node": ">=10"})
        );
        // An empty value removes what was there.
        entry.set_meta("engines", &json!({})).unwrap();
        assert!(entry.view().engines().is_none());
        entry.set_meta("hasInstallScript", &json!(true)).unwrap();
        assert!(entry.view().flag(Flag::HasInstallScript));
        // license: {type} is reduced to the type; other shapes pass through.
        entry
            .set_meta("license", &json!({"type": "ISC", "url": "u"}))
            .unwrap();
        assert_eq!(entry.view().license(), Some("ISC"));
        entry.set_meta("license", &json!({"url": "u"})).unwrap();
        assert_eq!(
            entry.view().field("license").unwrap().to_value(),
            json!({"url": "u"})
        );
        entry
            .set_meta("license", &json!({"type": "", "url": "u"}))
            .unwrap();
        assert_eq!(
            entry.view().field("license").unwrap().to_value(),
            json!({"type": "", "url": "u"})
        );
        // Only `license` gets that treatment.
        entry
            .set_meta("funding", &json!({"type": "github", "url": "u"}))
            .unwrap();
        assert_eq!(
            entry.view().funding().unwrap().to_value(),
            json!({"type": "github", "url": "u"})
        );
        assert!(entry.remove_field("funding"));
        assert!(!entry.remove_field("funding"));
    }

    #[test]
    fn dependency_maps_appear_and_disappear() {
        let mut lock = small();
        let mut root = lock.root_mut().unwrap();
        root.set_dep(DepKind::Dev, "semver", "^7.5.0").unwrap();
        root.set_dep(DepKind::Prod, "is-number", "^7.0.0").unwrap();
        root.set_dep(DepKind::Prod, "ms", "^2.1.3").unwrap();
        assert!(root.remove_dep(DepKind::Dev, "semver").unwrap());
        assert_eq!(
            text(&lock),
            SMALL.replace(
                "        \"ms\": \"2.1.3\"",
                "        \"is-number\": \"^7.0.0\",\n        \"ms\": \"^2.1.3\""
            )
        );
        let mut root = lock.root_mut().unwrap();
        assert!(root.remove_dep(DepKind::Prod, "ms").unwrap());
        assert!(root.remove_dep(DepKind::Prod, "is-number").unwrap());
        assert_eq!(
            root.view().field_names().collect::<Vec<_>>(),
            ["name", "version"]
        );
        // A map that is not a map is refused, not replaced.
        root.set_field("dependencies", &json!(["ms"])).unwrap();
        assert!(matches!(
            root.set_dep(DepKind::Prod, "ms", "1"),
            Err(LockError::FieldNotAnObject { field }) if field == "dependencies"
        ));
        assert!(matches!(
            root.remove_dep(DepKind::Prod, "ms"),
            Err(LockError::FieldNotAnObject { .. })
        ));
        // An unsortable name creates no empty map on its way to failing.
        assert!(matches!(
            root.set_dep(DepKind::Optional, "caf\u{e9}", "1"),
            Err(LockError::Unsortable(_))
        ));
        assert!(root.view().field("optionalDependencies").is_none());
    }

    #[test]
    fn a_new_lockfile_is_what_npm_would_start_from() {
        let mut lock = LockDoc::new(Style::npm_default());
        assert_eq!(
            text(&lock),
            "{\n  \"lockfileVersion\": 3,\n  \"requires\": true,\n  \"packages\": {}\n}\n"
        );
        assert!(lock.is_empty());
        lock.sync_root_identity(None, None, "my-dir").unwrap();
        lock.root_mut()
            .unwrap()
            .set_dep(DepKind::Prod, "ms", "2.1.3")
            .unwrap();
        lock.insert_value(
            "node_modules/ms",
            &json!({"license": "MIT", "integrity": "sha512-x", "version": "2.1.3", "resolved": "https://r/ms.tgz"}),
        )
        .unwrap();
        assert_eq!(
            text(&lock),
            r#"{
  "name": "my-dir",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "dependencies": {
        "ms": "2.1.3"
      }
    },
    "node_modules/ms": {
      "version": "2.1.3",
      "resolved": "https://r/ms.tgz",
      "integrity": "sha512-x",
      "license": "MIT"
    }
  }
}
"#
        );
        assert_eq!((lock.name(), lock.version()), (Some("my-dir"), None));
        // A manifest that gains a name and version: both copies follow.
        lock.sync_root_identity(Some("@me/app"), Some("0.1.0"), "my-dir")
            .unwrap();
        assert_eq!(
            (lock.name(), lock.version()),
            (Some("@me/app"), Some("0.1.0"))
        );
        let root = lock.root().unwrap();
        assert_eq!(
            (root.name(), root.version()),
            (Some("@me/app"), Some("0.1.0"))
        );
        assert_eq!(
            root.field_names().collect::<Vec<_>>(),
            ["name", "version", "dependencies"]
        );
        assert_eq!(
            lock.document()
                .root()
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["name", "version", "lockfileVersion", "requires", "packages"]
        );
        // ... and losing them again removes them from both.
        lock.sync_root_identity(None, None, "my-dir").unwrap();
        assert_eq!((lock.name(), lock.version()), (Some("my-dir"), None));
        assert_eq!(
            lock.root().unwrap().field_names().collect::<Vec<_>>(),
            ["dependencies"]
        );
        // Tabs and CRLF, no trailing newline.
        let style = Style {
            indent: "\t".to_string(),
            newline: crate::json::Newline::CrLf,
            trailing_newline: false,
        };
        assert_eq!(
            text(&LockDoc::new(style)),
            "{\r\n\t\"lockfileVersion\": 3,\r\n\t\"requires\": true,\r\n\t\"packages\": {}\r\n}"
        );
    }

    #[test]
    fn a_file_without_packages_gets_one_on_first_insert() {
        let mut lock =
            LockDoc::parse(b"{\n  \"name\": \"x\",\n  \"lockfileVersion\": 3\n}\n").unwrap();
        assert!(lock.is_empty());
        assert!(lock.get("node_modules/a").is_none());
        assert!(!lock.remove("node_modules/a"));
        lock.insert("node_modules/a")
            .unwrap()
            .set_version(Some("1.0.0"))
            .unwrap();
        assert_eq!(
            text(&lock),
            "{\n  \"name\": \"x\",\n  \"lockfileVersion\": 3,\n  \"packages\": {\n    \"node_modules/a\": {\n      \"version\": \"1.0.0\"\n    }\n  }\n}\n"
        );
        assert!(lock.remove("node_modules/a"));
        assert!(!lock.contains("node_modules/a"));
    }

    // An existing key outside printable ASCII blocks inserts that would have
    // to be ordered against it -- by name, without touching the file -- but
    // not reads, in-place edits or removal.
    #[test]
    fn an_unsortable_existing_key_is_reported_not_guessed_around() {
        let source = "{\n  \"lockfileVersion\": 3,\n  \"packages\": {\n    \"pkgs/caf\u{e9}/node_modules/a\": {\n      \"version\": \"1.0.0\"\n    }\n  }\n}\n";
        let mut lock = LockDoc::parse(source.as_bytes()).unwrap();
        assert_eq!(text(&lock), source);
        match lock.insert("node_modules/zzz") {
            Err(LockError::Unsortable(e)) => {
                assert_eq!(e.name, "pkgs/caf\u{e9}/node_modules/a");
                assert_eq!(e.character, '\u{e9}');
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(lock.root_mut(), Err(LockError::Unsortable(_))));
        assert_eq!(text(&lock), source);
        lock.get_mut("pkgs/caf\u{e9}/node_modules/a")
            .unwrap()
            .set_version(Some("1.0.1"))
            .unwrap();
        assert_eq!(text(&lock), source.replace("1.0.0", "1.0.1"));
        assert!(lock.remove("pkgs/caf\u{e9}/node_modules/a"));
        assert!(lock.is_empty());
    }

    #[test]
    fn canonical_node_sorts_every_depth_and_keeps_arrays() {
        let node = canonical_node(&json!({
            "z": {"b": 1, "a": {"y": 1, "x": [{"q": 1, "p": 2}, 3]}},
            "packages": 1,
            "m": [3, 1, 2],
            "name": {"k": 1},
            "a": "s",
            "10": true,
            "9": {"o": 1}
        }))
        .unwrap();
        assert_eq!(
            node.to_value().to_string(),
            r#"{"9":{"o":1},"10":true,"packages":1,"a":"s","m":[3,1,2],"name":{"k":1},"z":{"b":1,"a":{"x":[{"p":2,"q":1},3],"y":1}}}"#
        );
    }

    #[test]
    fn io_errors_name_the_file() {
        let missing = std::env::temp_dir().join(format!("oam-pkg-no-such-{}", std::process::id()));
        let path = missing.join("package-lock.json");
        let read = LockDoc::read(&path).unwrap_err();
        assert!(matches!(read, LockError::Read { .. }));
        assert!(read.to_string().starts_with("cannot read "));
        assert!(read.to_string().contains("package-lock.json"));
        let write = small().write_atomic(&path).unwrap_err();
        assert!(matches!(write, LockError::Write { .. }));
        assert!(write.to_string().starts_with("cannot write "));
    }
}
