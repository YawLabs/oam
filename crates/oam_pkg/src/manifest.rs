//! `package.json`, edited without disturbing it.
//!
//! A manifest is the user's file. They wrote it, they format it their way,
//! and they read its diffs. npm re-serialises the whole file on every save;
//! this module does less, on purpose: it holds the file as a lossless
//! [`json::Document`](crate::json::Document) and an edit rewrites **only the
//! dependency map it names**. Everything else -- key order, inline arrays,
//! escapes, blank lines, the indent, the line endings, the trailing newline
//! or its absence -- comes back byte for byte.
//!
//! What an edit does to the map it touches is what npm does
//! (`@npmcli/package-json`'s `update-dependencies.js`), as the before/after
//! pairs in `tests/fixtures/edit` show:
//!
//! * The map is re-sorted, whole, by `localeCompare(_, 'en')` (see
//!   [`collate`](crate::collate)), with names that are JavaScript array
//!   indices first in numeric order. A map that was out of order before the
//!   edit is in order after it.
//! * A map created by the edit is appended as the last key of the file.
//! * A map emptied by the edit is removed.
//!
//! The four operations here are primitives. npm layers policy on top of them
//! (an install into `dependencies` removes the name from `devDependencies`;
//! an optional dependency is not repeated in `dependencies`); that policy
//! belongs to the commands that call this module, which can express all of
//! it with [`Manifest::set_dep`], [`Manifest::remove_dep`],
//! [`Manifest::remove_dep_everywhere`] and [`Manifest::move_dep`].

use std::path::{Path, PathBuf};

use crate::atomic::write_atomic;
use crate::collate::{self, EnKey, Unsortable};
use crate::json::{Document, JsonError, Node, Object, Style};

/// One of the four dependency maps of a manifest (and of a lockfile's root
/// entry).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DepKind {
    /// `dependencies`.
    Prod,
    /// `devDependencies`.
    Dev,
    /// `optionalDependencies`.
    Optional,
    /// `peerDependencies`.
    Peer,
}

impl DepKind {
    /// All four, in a fixed order used for deterministic reporting and
    /// iteration of the four maps. This is NOT npm's dependency-load order
    /// (npm loads peer, prod, optional, dev, which `resolve` and `remove`
    /// apply separately).
    pub const ALL: [DepKind; 4] = [
        DepKind::Prod,
        DepKind::Optional,
        DepKind::Dev,
        DepKind::Peer,
    ];

    /// The key of the map in `package.json`.
    pub fn key(self) -> &'static str {
        match self {
            DepKind::Prod => "dependencies",
            DepKind::Dev => "devDependencies",
            DepKind::Optional => "optionalDependencies",
            DepKind::Peer => "peerDependencies",
        }
    }
}

/// Why a manifest could not be read, edited or written.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    /// The file is not JSON.
    #[error("package.json is not valid JSON: {0}")]
    Json(#[from] JsonError),
    /// The file is JSON, but its top level is not an object.
    #[error("package.json must hold a JSON object")]
    NotAnObject,
    /// A dependency map that is not an object (`"dependencies": []`).
    #[error("{section:?} in package.json must be an object")]
    SectionNotAnObject {
        /// The map's key.
        section: &'static str,
    },
    /// A dependency with an empty name.
    #[error("a dependency name cannot be empty")]
    EmptyName,
    /// A move of a dependency out of a map that does not list it.
    #[error("{name:?} is not in {section:?} of package.json")]
    NotInSection {
        /// The dependency.
        name: String,
        /// The map it was expected in.
        section: &'static str,
    },
    /// A name whose place in npm's order cannot be proven.
    #[error(transparent)]
    Unsortable(#[from] Unsortable),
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

/// A dependency name's place in a sorted map: array-index names first, by
/// number; the rest by English collation. Field order is the comparison.
type NameKey = (bool, u32, EnKey);

fn name_key(name: &str) -> Result<NameKey, Unsortable> {
    let en = collate::en_key(name)?;
    Ok(match collate::array_index(name) {
        Some(index) => (false, index, en),
        None => (true, 0, en),
    })
}

/// A `package.json` held losslessly.
#[derive(Debug, Clone)]
pub struct Manifest {
    doc: Document,
}

impl Manifest {
    /// Parses a manifest. Only its outermost shape is checked (a JSON
    /// object); a dependency map of the wrong type is reported by the edit
    /// that meets it.
    pub fn parse(bytes: &[u8]) -> Result<Manifest, ManifestError> {
        let doc = Document::parse(bytes)?;
        if !doc.root().is_object() {
            return Err(ManifestError::NotAnObject);
        }
        Ok(Manifest { doc })
    }

    /// Reads and parses the manifest at `path`.
    pub fn read(path: &Path) -> Result<Manifest, ManifestError> {
        let bytes = std::fs::read(path).map_err(|source| ManifestError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Manifest::parse(&bytes)
    }

    /// The file's bytes. For a parsed, unedited manifest: its input.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.doc.to_bytes()
    }

    /// The manifest as a plain JSON value.
    ///
    /// A lossy view, for the places that want the *content* rather than the
    /// formatting: the lockfile's root entry is written from it (npm mirrors
    /// the project's own fields there), and the resolver reads its dependency
    /// maps from it. Editing the result does NOT edit the manifest -- use the
    /// typed setters for that, which is the point of the document layer.
    pub fn to_value(&self) -> serde_json::Value {
        self.doc.to_value()
    }

    /// Writes the manifest to `path` atomically (see
    /// [`atomic`](crate::atomic)).
    pub fn write_atomic(&self, path: &Path) -> Result<(), ManifestError> {
        write_atomic(path, &self.to_bytes()).map_err(|source| ManifestError::Write {
            path: path.to_path_buf(),
            source,
        })
    }

    /// The formatting the file was written in.
    pub fn style(&self) -> &Style {
        self.doc.style()
    }

    fn top(&self) -> Option<&Object> {
        self.doc.root().as_object()
    }

    fn top_mut(&mut self) -> Result<&mut Object, ManifestError> {
        self.doc
            .root_mut()
            .as_object_mut()
            .ok_or(ManifestError::NotAnObject)
    }

    /// Any top-level field.
    pub fn field(&self, key: &str) -> Option<&Node> {
        self.top()?.get(key)
    }

    /// `name`, when it is a string.
    pub fn name(&self) -> Option<&str> {
        self.field("name")?.as_str()
    }

    /// `version`, when it is a string.
    pub fn version(&self) -> Option<&str> {
        self.field("version")?.as_str()
    }

    /// The members of one dependency map, in file order. Empty when the map
    /// is absent or is not an object. A range is whatever the file holds --
    /// normally a string.
    pub fn deps(&self, kind: DepKind) -> impl Iterator<Item = (&str, &Node)> {
        self.field(kind.key())
            .and_then(Node::as_object)
            .into_iter()
            .flat_map(Object::iter)
    }

    /// The range one dependency map gives for `name`, when it is a string.
    pub fn dep(&self, kind: DepKind, name: &str) -> Option<&str> {
        self.field(kind.key())?.as_object()?.get(name)?.as_str()
    }

    /// The maps that list `name`, in [`DepKind::ALL`] order.
    pub fn kinds_of(&self, name: &str) -> Vec<DepKind> {
        DepKind::ALL
            .into_iter()
            .filter(|kind| {
                self.field(kind.key())
                    .and_then(Node::as_object)
                    .is_some_and(|map| map.contains_key(name))
            })
            .collect()
    }

    /// Checks that `kind`'s map can be edited and re-sorted with `name` in
    /// it: it is absent or an object, and `name` and every name already in
    /// it have a proven place in npm's order. Every edit runs this before it
    /// changes anything, so a refused edit leaves the document untouched.
    fn check_editable(&self, kind: DepKind, name: &str) -> Result<(), ManifestError> {
        if name.is_empty() {
            return Err(ManifestError::EmptyName);
        }
        name_key(name)?;
        match self
            .top()
            .ok_or(ManifestError::NotAnObject)?
            .get(kind.key())
        {
            None => Ok(()),
            Some(Node::Object(map)) => {
                for existing in map.keys() {
                    name_key(existing)?;
                }
                Ok(())
            }
            Some(_) => Err(ManifestError::SectionNotAnObject {
                section: kind.key(),
            }),
        }
    }

    /// Puts `value` under `name` in `kind`'s map (created at the end of the
    /// file if absent), then sorts the map and lays it out one name per
    /// line. Callers have run [`Self::check_editable`].
    fn put(
        &mut self,
        kind: DepKind,
        name: &str,
        value: Node,
    ) -> Result<Option<Node>, ManifestError> {
        let top = self.top_mut()?;
        if !top.contains_key(kind.key()) {
            top.set(kind.key(), Node::Object(Object::new()));
        }
        let map = top
            .get_mut(kind.key())
            .and_then(Node::as_object_mut)
            .ok_or(ManifestError::SectionNotAnObject {
                section: kind.key(),
            })?;
        let previous = map.set(name, value);
        map.try_sort_by_key(|key, _| name_key(key))?;
        map.reset_layout();
        Ok(previous)
    }

    /// Takes `name` out of `kind`'s map, removing the map if that empties
    /// it and re-sorting it otherwise. Callers have run
    /// [`Self::check_editable`].
    fn take(&mut self, kind: DepKind, name: &str) -> Result<Option<Node>, ManifestError> {
        let top = self.top_mut()?;
        let Some(Node::Object(map)) = top.get_mut(kind.key()) else {
            return Ok(None);
        };
        let Some(removed) = map.remove(name) else {
            return Ok(None);
        };
        if map.is_empty() {
            top.remove(kind.key());
        } else {
            map.try_sort_by_key(|key, _| name_key(key))?;
            map.reset_layout();
        }
        Ok(Some(removed))
    }

    /// Adds `name` to `kind`'s map with `range`, or replaces its range.
    /// Returns the previous range when there was one and it was a string.
    ///
    /// The range is written as given: `^1.2.3`, `npm:other@1`, a URL, a
    /// `file:` path -- this module does not interpret it. Other maps are not
    /// consulted; see [`Self::move_dep`] to relocate a name.
    pub fn set_dep(
        &mut self,
        kind: DepKind,
        name: &str,
        range: &str,
    ) -> Result<Option<String>, ManifestError> {
        self.check_editable(kind, name)?;
        let previous = self.put(kind, name, Node::string(range))?;
        Ok(previous.and_then(|node| node.as_str().map(str::to_string)))
    }

    /// Removes `name` from `kind`'s map. Returns whether it was there; when
    /// it was not, nothing changes at all.
    pub fn remove_dep(&mut self, kind: DepKind, name: &str) -> Result<bool, ManifestError> {
        self.check_editable(kind, name)?;
        Ok(self.take(kind, name)?.is_some())
    }

    /// Removes `name` from every dependency map that lists it -- what an
    /// uninstall does. Returns the maps it was removed from. Nothing changes
    /// unless every dependency section is an object (one that is present but
    /// not an object, e.g. `"dependencies": ["x"]`, is refused with
    /// [`ManifestError::SectionNotAnObject`]) and every one of the maps the
    /// name is in can be edited.
    pub fn remove_dep_everywhere(&mut self, name: &str) -> Result<Vec<DepKind>, ManifestError> {
        // A section that is not an object is refused even when `kinds_of`
        // would skip it, and all four are checked before any edit.
        for kind in DepKind::ALL {
            if self
                .field(kind.key())
                .is_some_and(|node| node.as_object().is_none())
            {
                return Err(ManifestError::SectionNotAnObject {
                    section: kind.key(),
                });
            }
        }
        let kinds = self.kinds_of(name);
        for kind in &kinds {
            self.check_editable(*kind, name)?;
        }
        for kind in &kinds {
            self.take(*kind, name)?;
        }
        Ok(kinds)
    }

    /// Moves `name` from one dependency map to another, keeping its range
    /// (token and all) unless `range` supplies a new one. Fails with
    /// [`ManifestError::NotInSection`] when `from` does not list the name.
    /// Nothing changes unless both maps can be edited.
    pub fn move_dep(
        &mut self,
        name: &str,
        from: DepKind,
        to: DepKind,
        range: Option<&str>,
    ) -> Result<(), ManifestError> {
        self.check_editable(from, name)?;
        self.check_editable(to, name)?;
        let listed = self
            .field(from.key())
            .and_then(Node::as_object)
            .is_some_and(|map| map.contains_key(name));
        if !listed {
            return Err(ManifestError::NotInSection {
                name: name.to_string(),
                section: from.key(),
            });
        }
        if from == to {
            if let Some(range) = range {
                self.put(to, name, Node::string(range))?;
            }
            return Ok(());
        }
        let Some(existing) = self.take(from, name)? else {
            return Ok(());
        };
        let value = match range {
            Some(range) => Node::string(range),
            None => existing,
        };
        self.put(to, name, value)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Hand-written, the way a person formats a manifest: inline arrays, an
    // escape, a blank line, four-space indent, no trailing newline.
    const HAND: &str = "{\n    \"name\": \"app\",\n    \"version\": \"1.0.0\",\n    \"files\": [\"dist\", \"README.md\"],\n\n    \"dependencies\": {\n        \"zod\": \"^3.0.0\",\n        \"ms\": \"2.1.3\"\n    },\n    \"scripts\": { \"t\\u0065st\": \"node --test\" },\n    \"devDependencies\": {\"semver\":\"^7.5.0\"}\n}";

    fn hand() -> Manifest {
        Manifest::parse(HAND.as_bytes()).unwrap()
    }

    fn text(manifest: &Manifest) -> String {
        String::from_utf8(manifest.to_bytes()).unwrap()
    }

    #[test]
    fn an_unedited_manifest_is_its_input() {
        assert_eq!(text(&hand()), HAND);
    }

    #[test]
    fn reading() {
        let manifest = hand();
        assert_eq!(manifest.name(), Some("app"));
        assert_eq!(manifest.version(), Some("1.0.0"));
        assert_eq!(manifest.style().indent, "    ");
        assert!(!manifest.style().trailing_newline);
        assert_eq!(manifest.dep(DepKind::Prod, "ms"), Some("2.1.3"));
        assert_eq!(manifest.dep(DepKind::Dev, "ms"), None);
        assert_eq!(
            manifest
                .deps(DepKind::Prod)
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            ["zod", "ms"]
        );
        assert_eq!(manifest.deps(DepKind::Peer).count(), 0);
        assert_eq!(manifest.kinds_of("semver"), [DepKind::Dev]);
        assert!(manifest.kinds_of("nope").is_empty());
        assert_eq!(
            manifest.field("files").unwrap().to_value(),
            serde_json::json!(["dist", "README.md"])
        );
    }

    // Only the edited map changes: it is sorted and laid out; the inline
    // array, the blank line, the escaped key and the other map are not
    // touched.
    #[test]
    fn an_edit_rewrites_one_map_and_nothing_else() {
        let mut manifest = hand();
        assert_eq!(
            manifest.set_dep(DepKind::Prod, "Abc", "^1.0.0").unwrap(),
            None
        );
        assert_eq!(
            text(&manifest),
            HAND.replace(
                "        \"zod\": \"^3.0.0\",\n        \"ms\": \"2.1.3\"\n",
                "        \"Abc\": \"^1.0.0\",\n        \"ms\": \"2.1.3\",\n        \"zod\": \"^3.0.0\"\n"
            )
        );
        // The inline map is laid out when it is the one edited.
        let mut manifest = hand();
        assert_eq!(
            manifest.set_dep(DepKind::Dev, "semver", "^7.6.0").unwrap(),
            Some("^7.5.0".to_string())
        );
        assert_eq!(
            text(&manifest),
            HAND.replace(
                "{\"semver\":\"^7.5.0\"}",
                "{\n        \"semver\": \"^7.6.0\"\n    }"
            )
        );
    }

    #[test]
    fn a_new_map_goes_last_and_an_emptied_one_goes_away() {
        let mut manifest = hand();
        manifest.set_dep(DepKind::Peer, "react", ">=16").unwrap();
        assert_eq!(
            text(&manifest),
            format!(
                "{},\n    \"peerDependencies\": {{\n        \"react\": \">=16\"\n    }}\n}}",
                HAND.strip_suffix("\n}").unwrap()
            )
        );
        assert!(manifest.remove_dep(DepKind::Peer, "react").unwrap());
        assert_eq!(text(&manifest), HAND);
        // Removing the last-listed map's only name removes its comma too.
        assert!(manifest.remove_dep(DepKind::Dev, "semver").unwrap());
        assert_eq!(
            text(&manifest),
            HAND.replace(",\n    \"devDependencies\": {\"semver\":\"^7.5.0\"}", "")
        );
    }

    #[test]
    fn removing_what_is_not_there_changes_nothing() {
        let mut manifest = hand();
        assert!(!manifest.remove_dep(DepKind::Prod, "nope").unwrap());
        assert!(!manifest.remove_dep(DepKind::Optional, "ms").unwrap());
        assert!(manifest.remove_dep_everywhere("nope").unwrap().is_empty());
        // Not even the unsorted map is tidied by a no-op.
        assert_eq!(text(&manifest), HAND);
    }

    #[test]
    fn remove_everywhere_and_move() {
        let source = "{\n  \"dependencies\": {\n    \"a\": \"1\",\n    \"x\": \"\\u005e2\"\n  },\n  \"peerDependencies\": {\n    \"x\": \">=2\"\n  }\n}\n";
        let mut manifest = Manifest::parse(source.as_bytes()).unwrap();
        assert_eq!(manifest.kinds_of("x"), [DepKind::Prod, DepKind::Peer]);
        assert_eq!(
            manifest.remove_dep_everywhere("x").unwrap(),
            [DepKind::Prod, DepKind::Peer]
        );
        assert_eq!(
            text(&manifest),
            "{\n  \"dependencies\": {\n    \"a\": \"1\"\n  }\n}\n"
        );

        // A move without a new range carries the token over as written.
        let mut manifest = Manifest::parse(source.as_bytes()).unwrap();
        manifest
            .move_dep("x", DepKind::Prod, DepKind::Dev, None)
            .unwrap();
        assert_eq!(
            text(&manifest),
            "{\n  \"dependencies\": {\n    \"a\": \"1\"\n  },\n  \"peerDependencies\": {\n    \"x\": \">=2\"\n  },\n  \"devDependencies\": {\n    \"x\": \"\\u005e2\"\n  }\n}\n"
        );
        assert_eq!(manifest.dep(DepKind::Dev, "x"), Some("^2"));
        // ... with one, it replaces it; an existing target is overwritten.
        manifest
            .move_dep("x", DepKind::Dev, DepKind::Peer, Some("^3"))
            .unwrap();
        assert_eq!(
            text(&manifest),
            "{\n  \"dependencies\": {\n    \"a\": \"1\"\n  },\n  \"peerDependencies\": {\n    \"x\": \"^3\"\n  }\n}\n"
        );
        // Moving onto itself only applies the range.
        manifest
            .move_dep("x", DepKind::Peer, DepKind::Peer, Some("^4"))
            .unwrap();
        manifest
            .move_dep("x", DepKind::Peer, DepKind::Peer, None)
            .unwrap();
        assert_eq!(manifest.dep(DepKind::Peer, "x"), Some("^4"));
        assert_eq!(manifest.kinds_of("x"), [DepKind::Peer]);
        let before = text(&manifest);
        match manifest.move_dep("a", DepKind::Dev, DepKind::Prod, None) {
            Err(ManifestError::NotInSection { name, section }) => {
                assert_eq!((name.as_str(), section), ("a", "devDependencies"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(text(&manifest), before);
    }

    #[test]
    fn refused_edits_are_named_and_leave_the_file_alone() {
        let source = "{\n  \"dependencies\": [\"ms\"],\n  \"devDependencies\": {\n    \"caf\u{e9}\": \"1\",\n    \"a\": \"1\"\n  },\n  \"optionalDependencies\": {\n    \"o\": \"1\"\n  }\n}\n";
        let mut manifest = Manifest::parse(source.as_bytes()).unwrap();
        assert!(matches!(
            manifest.set_dep(DepKind::Prod, "ms", "1"),
            Err(ManifestError::SectionNotAnObject {
                section: "dependencies"
            })
        ));
        assert!(matches!(
            manifest.remove_dep(DepKind::Prod, "ms"),
            Err(ManifestError::SectionNotAnObject { .. })
        ));
        assert!(matches!(
            manifest.set_dep(DepKind::Optional, "", "1"),
            Err(ManifestError::EmptyName)
        ));
        // A name already in the map that cannot be sorted blocks the edit...
        match manifest.set_dep(DepKind::Dev, "b", "1") {
            Err(ManifestError::Unsortable(e)) => assert_eq!(e.name, "caf\u{e9}"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            manifest.remove_dep(DepKind::Dev, "a"),
            Err(ManifestError::Unsortable(_))
        ));
        // ... as does the new name itself, and a move whose far end is
        // refused does not half-happen.
        assert!(matches!(
            manifest.set_dep(DepKind::Optional, "na\u{ef}ve", "1"),
            Err(ManifestError::Unsortable(_))
        ));
        assert!(matches!(
            manifest.move_dep("o", DepKind::Optional, DepKind::Dev, None),
            Err(ManifestError::Unsortable(_))
        ));
        assert!(matches!(
            manifest.move_dep("o", DepKind::Optional, DepKind::Prod, None),
            Err(ManifestError::SectionNotAnObject { .. })
        ));
        assert_eq!(text(&manifest), source);
        assert_eq!(manifest.kinds_of("ms"), []);

        // `remove_dep_everywhere` refuses a present non-object section too,
        // even for a name that is in none of them, and leaves the file alone.
        let unsectioned = "{\n  \"dependencies\": [\"x\"],\n  \"devDependencies\": {\n    \"ms\": \"1\"\n  }\n}\n";
        let mut manifest = Manifest::parse(unsectioned.as_bytes()).unwrap();
        match manifest.remove_dep_everywhere("x") {
            Err(ManifestError::SectionNotAnObject { section }) => {
                assert_eq!(section, "dependencies");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(manifest.to_bytes(), unsectioned.as_bytes());
        // The same refusal for a name that IS in an editable map: nothing is
        // removed from `devDependencies`.
        match manifest.remove_dep_everywhere("ms") {
            Err(ManifestError::SectionNotAnObject { section }) => {
                assert_eq!(section, "dependencies");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(manifest.to_bytes(), unsectioned.as_bytes());
        assert_eq!(manifest.kinds_of("ms"), [DepKind::Dev]);

        let parse = |text: &str| Manifest::parse(text.as_bytes());
        assert!(matches!(parse("[]"), Err(ManifestError::NotAnObject)));
        assert!(matches!(parse("\"x\""), Err(ManifestError::NotAnObject)));
        assert_eq!(
            parse("{,}").unwrap_err().to_string(),
            "package.json is not valid JSON: unexpected character ',' at line 1, column 2"
        );
    }

    // `remove_dep_everywhere` checks all four sections, not only the one
    // holding the name: a present non-object `peerDependencies` is refused by
    // its own name (the last kind in `DepKind::ALL`) and nothing changes.
    #[test]
    fn remove_dep_everywhere_refuses_a_non_object_peer_section() {
        let source = "{\"name\":\"x\",\"peerDependencies\":[\"y\"]}";
        let mut manifest = Manifest::parse(source.as_bytes()).unwrap();
        match manifest.remove_dep_everywhere("y") {
            Err(ManifestError::SectionNotAnObject { section }) => {
                assert_eq!(section, "peerDependencies");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(text(&manifest), source);
    }

    #[test]
    fn empty_and_one_line_manifests() {
        let mut manifest = Manifest::parse(b"{}").unwrap();
        manifest.set_dep(DepKind::Prod, "ms", "^2.1.3").unwrap();
        assert_eq!(
            text(&manifest),
            "{\n  \"dependencies\": {\n    \"ms\": \"^2.1.3\"\n  }\n}"
        );
        // A one-line file stays one line, as npm re-serialises it.
        let mut manifest =
            Manifest::parse(b"{\"name\":\"x\",\"dependencies\":{\"b\":\"1\"}}").unwrap();
        manifest.set_dep(DepKind::Prod, "a", "2").unwrap();
        assert_eq!(
            text(&manifest),
            "{\"name\":\"x\",\"dependencies\":{\"a\":\"2\",\"b\":\"1\"}}"
        );
    }

    #[test]
    fn array_index_names_sort_first_numerically() {
        let mut manifest =
            Manifest::parse(b"{\n  \"dependencies\": {\n    \"ms\": \"1\"\n  }\n}\n").unwrap();
        for name in ["10", "7zip-bin", "7", "@s/x", "0", "007"] {
            manifest.set_dep(DepKind::Prod, name, "*").unwrap();
        }
        assert_eq!(
            manifest
                .deps(DepKind::Prod)
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            ["0", "7", "10", "@s/x", "007", "7zip-bin", "ms"]
        );
    }

    #[test]
    fn io_round_trip_and_errors() {
        let dir = std::env::temp_dir().join(format!("oam-pkg-manifest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("package.json");
        let mut manifest = hand();
        manifest.write_atomic(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), HAND.as_bytes());
        manifest
            .set_dep(DepKind::Prod, "left-pad", "1.3.0")
            .unwrap();
        manifest.write_atomic(&path).unwrap();
        let reread = Manifest::read(&path).unwrap();
        assert_eq!(reread.dep(DepKind::Prod, "left-pad"), Some("1.3.0"));
        assert_eq!(text(&reread), text(&manifest));
        let missing = dir.join("absent").join("package.json");
        let read = Manifest::read(&missing).unwrap_err();
        assert!(matches!(read, ManifestError::Read { .. }));
        assert!(read.to_string().starts_with("cannot read "));
        assert!(matches!(
            manifest.write_atomic(&missing),
            Err(ManifestError::Write { .. })
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
