//! `oam remove`: the lockfile and manifest transform behind it.
//!
//! Removing a dependency is three separate jobs, and npm does them in this
//! order (arborist drops the edge, recomputes the flags on the ideal tree,
//! then writes the shrinkwrap from it):
//!
//! 1. **The manifest and the root entry lose the name.** Every dependency map
//!    of `package.json` that lists it, and the same maps on the lockfile's
//!    root entry (`packages[""]`), which mirror it.
//! 2. **Nodes nothing reachable depends on any more are dropped** -- without
//!    re-hoisting anything. npm does not re-place a surviving package when a
//!    removal frees a slot, so neither does this: the tree is exactly what it
//!    was, minus the orphaned subtrees. A re-hoist would move packages between
//!    `node_modules` levels, and a wrong placement is a runtime bug -- module
//!    resolution stops at the first `node_modules/<name>` it finds walking up.
//! 3. **The `dev` / `optional` / `devOptional` / `peer` flags are recomputed**
//!    for everything that survives, because a package can stop being dev-only
//!    (or stop being optional) when the edge that made it so goes away.
//!
//! # The graph
//!
//! The `packages` map of a version-3 lockfile is a flat map of paths, not a
//! tree, so this module rebuilds the tree from the keys. A key is a path from
//! the project root: `node_modules/ms`, `node_modules/@scope/bar`, or nested,
//! `node_modules/react/node_modules/scheduler`. A node's parent is the key
//! before the last `/node_modules/`, and a dependency is looked up by walking
//! that chain outward, which is what Node itself does at runtime.
//!
//! # The flags
//!
//! Reproduced from arborist's `calc-dep-flags.js` and the flag block of
//! `shrinkwrap.js`'s `metaFromNode`, not from a description of them:
//!
//! * Every flag starts **true** (`Node#resetDepFlags`); the root's start false
//!   (`Node#unsetDepFlags`).
//! * An edge *unsets* flags on its target: a production edge clears `dev`,
//!   `optional` and `devOptional`; a dev edge clears `optional`,
//!   `devOptional` and `peer`; and so on. Unsetting is one-way, so the walk
//!   reaches the same fixpoint whatever order it visits in, and a node is
//!   re-queued whenever one of its flags changes.
//! * A node's `devOptional` is cleared at the end if it is also `dev` or
//!   `optional`: the flag means "dev *or* optional, but neither alone".
//! * npm writes each flag **only when true**, and a node that is `extraneous`
//!   gets that flag *alone*.
//!
//! # What is refused
//!
//! Workspaces. A workspace member is keyed by its directory rather than by a
//! `node_modules` path, and the root entry lists it under `workspaces`; the
//! reachability walk would read the member as an orphan and delete it. A
//! lockfile whose root entry has a `workspaces` field is refused by name
//! instead of half-handled. A lockfile with no root entry is refused too --
//! there is nothing to be reachable from.
//!
//! # The flag pass is shared
//!
//! [`entry_dep_flags`] exposes the same `calc_flags` walk to the lockfile
//! writer, which cannot compute the flags for itself: `peer` and `extraneous`
//! are properties of which edges reach a node over the whole graph, not of one
//! entry. That is why there is one implementation and not two.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use crate::json::Node;
use crate::lockdoc::{EntryRef, Flag, LockDoc, LockError, ROOT_KEY};
use crate::manifest::{DepKind, Manifest, ManifestError};

// ── Errors ──────────────────────────────────────────────────────────────

/// Why a removal could not be performed.
#[derive(Debug, thiserror::Error)]
pub enum RemoveError {
    /// The manifest could not be edited.
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    /// The lockfile could not be read or edited.
    #[error(transparent)]
    Lock(#[from] LockError),
    /// The project holds a shape this transform does not model. Nothing is
    /// changed when this is returned.
    #[error("cannot remove from this project: {what}")]
    Unsupported {
        /// What was found, named for a reader who has to act on it.
        what: String,
    },
}

// ── The result ──────────────────────────────────────────────────────────

/// What one removal did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Removal {
    /// The names a dependency map of the manifest listed, so both the
    /// manifest and the lockfile's root entry changed.
    pub removed: Vec<String>,
    /// The names that were not a *direct* dependency of the project -- no
    /// dependency map of `package.json` listed them. npm reports these and
    /// carries on, so this is not an error.
    ///
    /// A name that is only a transitive dependency lands here and is NOT
    /// removed: taking it out would mean deleting the edge from whichever
    /// package depends on it, which changes that package's own manifest
    /// relationship. npm supports that (`npm uninstall` on a transitive dep
    /// drops the node); this transform does not, yet.
    pub absent: Vec<String>,
    /// The `packages` keys dropped because nothing reachable depended on them
    /// any more, in file order.
    pub pruned: Vec<String>,
}

// ── Edge kinds ──────────────────────────────────────────────────────────

/// The kind of edge a dependency map produces.
///
/// The *load order* is npm's, from `Node#_loadDeps`: peer, prod, optional,
/// dev. It is load-bearing because each `#loadDepType` call replaces the edge
/// already under that name (`edgesOut` holds one edge per name), so for a name
/// listed in more than one map the last kind loaded wins -- `dev` beats
/// `optional` beats `prod` beats `peer`. [`Graph::dep_kinds`] emits the pairs
/// in that order and keeps the last, which is how that is realised here.
/// Each kind also unsets a different set of flags on its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeKind {
    /// `peerDependencies`, not marked optional in `peerDependenciesMeta`.
    Peer,
    /// `peerDependencies` marked `{ "optional": true }`.
    PeerOptional,
    /// `dependencies`.
    Prod,
    /// `optionalDependencies`.
    Optional,
    /// `devDependencies`. Loaded only for a *top* node (the project root and
    /// link targets), which is why an installed package's own
    /// `devDependencies` never produce edges.
    Dev,
}

impl EdgeKind {
    /// Whether this is a dev edge (`Edge#dev`).
    fn dev(self) -> bool {
        self == EdgeKind::Dev
    }

    /// Whether this is an optional edge (`Edge#optional`: `optional` or
    /// `peerOptional`).
    fn optional(self) -> bool {
        matches!(self, EdgeKind::Optional | EdgeKind::PeerOptional)
    }

    /// Whether this is a peer edge (`Edge#peer`: `peer` or `peerOptional`).
    fn peer(self) -> bool {
        matches!(self, EdgeKind::Peer | EdgeKind::PeerOptional)
    }
}

/// One resolved dependency edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Edge {
    kind: EdgeKind,
    /// The `packages` index of the node that satisfies it.
    to: usize,
}

// ── The flags ───────────────────────────────────────────────────────────

/// One node's dependency flags, before they are written back.
///
/// `extraneous` is here, and it is not a constant. npm unsets it on an edge's
/// target *unless the edge is an optional peer* (`!(peer && optional)` in
/// `calc-dep-flags.js`), so a node reachable only through an optional
/// `peerDependenciesMeta` edge stays extraneous, and npm's writer then emits
/// `extraneous: true` -- and nothing else -- for it. Real lockfiles contain
/// exactly those entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Flags {
    dev: bool,
    optional: bool,
    dev_optional: bool,
    peer: bool,
    extraneous: bool,
}

impl Flags {
    /// What every non-root node starts as (`Node#resetDepFlags`).
    const ALL: Flags = Flags {
        dev: true,
        optional: true,
        dev_optional: true,
        peer: true,
        extraneous: true,
    };

    /// What the root starts as (`Node#unsetDepFlags`).
    const NONE: Flags = Flags {
        dev: false,
        optional: false,
        dev_optional: false,
        peer: false,
        extraneous: false,
    };
}

// ── Keys ────────────────────────────────────────────────────────────────

/// The key of the `node_modules` directory a key sits in, or `None` when the
/// key is not inside one.
///
/// `node_modules/ms` -> `""` (the project root's own `node_modules`),
/// `node_modules/react/node_modules/scheduler` -> `node_modules/react`, and
/// `local` -> `None`.
fn parent_key(key: &str) -> Option<&str> {
    if let Some(at) = key.rfind("/node_modules/") {
        return Some(&key[..at]);
    }
    if key.starts_with("node_modules/") {
        return Some("");
    }
    None
}

// ── The graph ───────────────────────────────────────────────────────────

/// The `packages` map read as a dependency tree.
struct Graph {
    /// Every key, in file order.
    keys: Vec<String>,
    /// Key -> its index.
    index_of: HashMap<String, usize>,
    /// Each node's resolved outgoing edges.
    edges: Vec<Vec<Edge>>,
    /// Each node's nearest `node_modules` ancestor, if it has one.
    parents: Vec<Option<usize>>,
    /// The index of the root entry.
    root: usize,
}

impl Graph {
    /// Rebuilds the tree from the flat `packages` map.
    ///
    /// Refuses, before touching anything, the shapes this transform does not
    /// model: no root entry, a `workspaces` field, a `link` entry, or a key
    /// that is neither the root nor a valid package path
    /// ([`crate::lockdoc::package_name_of_key`]).
    fn build(lock: &LockDoc) -> Result<Graph, RemoveError> {
        let keys: Vec<String> = lock.keys().map(str::to_string).collect();
        let index_of: HashMap<String, usize> = keys
            .iter()
            .enumerate()
            .map(|(index, key)| (key.clone(), index))
            .collect();
        let root = *index_of
            .get(ROOT_KEY)
            .ok_or_else(|| RemoveError::Unsupported {
                what: "the lockfile has no root entry (packages[\"\"])".to_string(),
            })?;

        if let Some(root_entry) = lock.root()
            && root_entry.field("workspaces").is_some()
        {
            return Err(RemoveError::Unsupported {
                what: "the lockfile describes a workspace (its root entry has a \"workspaces\" \
                       field), and a workspace member is keyed by its directory rather than by a \
                       node_modules path, so a removal cannot tell a member from an orphan"
                    .to_string(),
            });
        }

        for key in &keys {
            if *key == ROOT_KEY {
                continue;
            }
            // The installer's own key rule: a key must be a real
            // `node_modules/<name>` path, not merely a string that contains
            // `node_modules/` somewhere (which would admit `xnode_modules/y`
            // or a `..` segment).
            if crate::lockdoc::package_name_of_key(key).is_some() {
                continue;
            }
            return Err(RemoveError::Unsupported {
                what: format!(
                    "the lockfile has an entry {key:?} that is not a node_modules path (a \
                     workspace member or a linked directory)"
                ),
            });
        }

        for key in &keys {
            let Some(entry) = lock.get(key) else { continue };
            if entry.flag(Flag::Link) {
                return Err(RemoveError::Unsupported {
                    what: format!(
                        "the lockfile has a link entry {key:?} (a `file:` dependency directory), \
                         which this transform does not follow yet"
                    ),
                });
            }
        }

        let mut parents = vec![None; keys.len()];
        for (index, key) in keys.iter().enumerate() {
            if index == root {
                continue;
            }
            parents[index] = Some(Self::nearest_ancestor(key, &index_of, root));
        }

        let mut graph = Graph {
            keys,
            index_of,
            edges: Vec::new(),
            parents,
            root,
        };
        let edges = graph.build_edges(lock);
        graph.edges = edges;
        Ok(graph)
    }

    /// The nearest ancestor of `key` that has an entry, else the root.
    fn nearest_ancestor(key: &str, index_of: &HashMap<String, usize>, root: usize) -> usize {
        let mut current = key;
        while let Some(parent) = parent_key(current) {
            if parent.is_empty() {
                return root;
            }
            if let Some(&index) = index_of.get(parent) {
                return index;
            }
            // The `node_modules` directory's own directory is not itself a
            // package entry (a nested key under a package that was never
            // installed): keep walking outward, as Node does.
            current = parent;
        }
        root
    }

    /// Resolves one dependency name from `from`, the way Node does: the
    /// nearest `node_modules` directory walking outward that holds it.
    fn resolve(&self, from: usize, name: &str) -> Option<usize> {
        let mut node = from;
        loop {
            let candidate = if node == self.root {
                format!("node_modules/{name}")
            } else {
                format!("{}/node_modules/{name}", self.keys[node])
            };
            if let Some(&index) = self.index_of.get(&candidate) {
                return Some(index);
            }
            if node == self.root {
                return None;
            }
            node = self.parents[node].unwrap_or(self.root);
        }
    }

    /// Whether a node's `devDependencies` produce edges: npm loads them only
    /// for a *top* node (`Node#_loadDeps`), and with links refused the only
    /// top node is the root.
    fn is_top(&self, index: usize) -> bool {
        index == self.root
    }
    /// The `(name, kind)` pairs an entry's dependency maps produce, in npm's
    /// load order, so a name listed twice keeps the last kind.
    fn dep_kinds(entry: EntryRef<'_>, is_top: bool) -> Vec<(String, EdgeKind)> {
        // One reading view of `peerDependenciesMeta` per entry, shared by
        // every peer name; the optional-peer rule itself lives in `entry`.
        let meta = entry.field("peerDependenciesMeta").map(Node::to_value);
        let mut out = Vec::new();
        for (name, _) in entry.deps(DepKind::Peer) {
            let kind = if crate::entry::optional_peer(meta.as_ref(), name) {
                EdgeKind::PeerOptional
            } else {
                EdgeKind::Peer
            };
            out.push((name.to_string(), kind));
        }
        for (name, _) in entry.deps(DepKind::Prod) {
            out.push((name.to_string(), EdgeKind::Prod));
        }
        for (name, _) in entry.deps(DepKind::Optional) {
            out.push((name.to_string(), EdgeKind::Optional));
        }
        if is_top {
            for (name, _) in entry.deps(DepKind::Dev) {
                out.push((name.to_string(), EdgeKind::Dev));
            }
        }
        out
    }

    /// Every node's resolved edges.
    fn build_edges(&self, lock: &LockDoc) -> Vec<Vec<Edge>> {
        let mut edges = Vec::with_capacity(self.keys.len());
        for (index, key) in self.keys.iter().enumerate() {
            let Some(entry) = lock.get(key) else {
                edges.push(Vec::new());
                continue;
            };
            // Last kind loaded wins, so a later kind overwrites an earlier
            // one under the same name.
            let mut by_name: HashMap<String, EdgeKind> = HashMap::new();
            for (name, kind) in Self::dep_kinds(entry, self.is_top(index)) {
                by_name.insert(name, kind);
            }
            let mut resolved: Vec<(String, Edge)> = Vec::new();
            for (name, kind) in by_name {
                if let Some(to) = self.resolve(index, &name) {
                    resolved.push((name, Edge { kind, to }));
                }
            }
            // Deterministic order: the flag walk reaches the same fixpoint in
            // any order (unsets are one-way), but a stable one keeps the
            // transform reproducible.
            resolved.sort_by(|a, b| a.0.cmp(&b.0));
            edges.push(resolved.into_iter().map(|(_, edge)| edge).collect());
        }
        edges
    }

    /// The nodes reachable from the root, the root included.
    fn reachable(&self) -> HashSet<usize> {
        let mut seen = HashSet::new();
        let mut queue = VecDeque::new();
        seen.insert(self.root);
        queue.push_back(self.root);
        while let Some(node) = queue.pop_front() {
            for edge in &self.edges[node] {
                if seen.insert(edge.to) {
                    queue.push_back(edge.to);
                }
            }
        }
        seen
    }

    /// Recomputes the dependency flags over `live`, from arborist's
    /// `calc-dep-flags.js`.
    fn calc_flags(&self, live: &HashSet<usize>) -> Vec<Flags> {
        let mut flags = vec![Flags::ALL; self.keys.len()];
        flags[self.root] = Flags::NONE;
        let mut queue = VecDeque::new();
        queue.push_back(self.root);
        while let Some(node) = queue.pop_front() {
            let from = flags[node];
            for edge in &self.edges[node] {
                let to = edge.to;
                let mut target = flags[to];
                let mut changed = false;
                let (dev, optional, peer) =
                    (edge.kind.dev(), edge.kind.optional(), edge.kind.peer());
                // Only an optional *peer* edge leaves its target extraneous.
                if target.extraneous && !from.extraneous && !(peer && optional) {
                    target.extraneous = false;
                    changed = true;
                }
                if target.dev && !from.dev && !dev {
                    target.dev = false;
                    changed = true;
                }
                if target.optional && !from.optional && !optional {
                    target.optional = false;
                    changed = true;
                }
                if target.dev_optional
                    && !from.dev_optional
                    && !from.dev
                    && !from.optional
                    && !dev
                    && !optional
                {
                    target.dev_optional = false;
                    changed = true;
                }
                if target.peer && !from.peer && !peer {
                    target.peer = false;
                    changed = true;
                }
                if changed {
                    flags[to] = target;
                    queue.push_back(to);
                }
            }
        }
        // `devOptional` means "dev *or* optional, but neither alone": a node
        // that is also plainly dev or plainly optional loses it.
        for &index in live {
            if index != self.root
                && flags[index].dev_optional
                && (flags[index].dev || flags[index].optional)
            {
                flags[index].dev_optional = false;
            }
        }
        flags
    }
}

// ── The flag pass, shared with the lockfile writer ──────────────────────

/// The dependency flags npm would write for one entry, after the reachability
/// pass. The `peer` flag is only knowable from the whole graph, which is why
/// there is no way to compute it from one entry alone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EntryDepFlags {
    /// `dev`: reachable only through `devDependencies`.
    pub dev: bool,
    /// `optional`: reachable only through an optional edge (an
    /// `optionalDependencies` edge, or an optional peer).
    pub optional: bool,
    /// `devOptional`: dev *or* optional, but neither alone.
    pub dev_optional: bool,
    /// `peer`: reachable only through peer edges.
    pub peer: bool,
    /// `extraneous`: present but reachable from no edge at all (npm writes
    /// this flag alone).
    pub extraneous: bool,
}

/// Computes the `dev`/`optional`/`devOptional`/`peer`/`extraneous` flags for
/// every entry in `lock`, in `lock.keys()` order.
///
/// This is the same `calc_flags` pass that `remove` runs over the surviving
/// tree, exposed so the lockfile WRITER can reuse it instead of re-deriving
/// the flags itself. That matters for exactly one flag: `peer` cannot be
/// computed from an entry in isolation -- it is a property of which edges
/// reach it over the whole graph -- so a writer that guessed would get it
/// wrong. Before this, `write_lockfile_from_tree` hardcoded `peer: false`,
/// which silently dropped the flag from every lockfile oam wrote.
///
/// Returns one `EntryDepFlags` per key, aligned with `lock.keys()`. The root
/// entry's flags are all false (npm never writes them for the project).
///
/// # Errors
///
/// [`RemoveError::Unsupported`] for a lockfile shape the flag walk does not
/// model (no root entry, a workspace, a `link` entry, a key that is not a
/// `node_modules` path) -- the same refusals [`remove`] makes, because it is
/// the same graph.
pub fn entry_dep_flags(lock: &LockDoc) -> Result<Vec<EntryDepFlags>, RemoveError> {
    let graph = Graph::build(lock)?;
    let live = graph.reachable();
    let flags = graph.calc_flags(&live);
    Ok(flags
        .into_iter()
        .enumerate()
        .map(|(index, want)| {
            if index == graph.root {
                return EntryDepFlags::default();
            }
            // npm's writer rule (`metaFromNode`), exactly: an extraneous node
            // gets that flag alone; otherwise `dev` and `optional` stand
            // independently, `devOptional` is written only when neither of
            // those is set, and `peer` stands on its own.
            if want.extraneous {
                EntryDepFlags {
                    extraneous: true,
                    ..EntryDepFlags::default()
                }
            } else {
                EntryDepFlags {
                    dev: want.dev,
                    optional: want.optional,
                    dev_optional: want.dev_optional && !want.dev && !want.optional,
                    peer: want.peer,
                    extraneous: false,
                }
            }
        })
        .collect())
}

// ── The transform ───────────────────────────────────────────────────────

/// Removes `names` from the manifest and the lockfile, in memory.
///
/// Neither file is written: the caller decides when, so a run that fails
/// part-way leaves the project as it was (see the module docs on the ordering
/// this mirrors). Returns what changed.
///
/// Removing a name that is not a dependency is not an error -- npm reports it
/// and removes whatever it can -- so those names land in
/// [`Removal::absent`].
///
/// # Errors
///
/// [`RemoveError::Unsupported`] when the project holds a shape this transform
/// does not model (workspaces, a `link` entry, a key that is not a
/// `node_modules` path, no root entry). Nothing is changed in that case.
pub fn remove(
    manifest: &mut Manifest,
    lock: &mut LockDoc,
    names: &[String],
) -> Result<Removal, RemoveError> {
    let mut removal = Removal::default();

    // Validate the lockfile's shape FIRST, before either file is edited, so a
    // refusal leaves both of them exactly as they were. `root_mut` below
    // would otherwise *create* a missing root entry, turning the "no root
    // entry" refusal into silent damage. The root entry's four dependency
    // sections are checked as objects here too: `remove_dep` below would
    // refuse a non-object section (FieldNotAnObject), but only after the
    // manifest had already been edited.
    Graph::build(lock)?;
    let root_entry = lock.root().ok_or_else(|| RemoveError::Unsupported {
        what: "the lockfile has no root entry (packages[\"\"])".to_string(),
    })?;
    for kind in DepKind::ALL {
        if root_entry
            .field(kind.key())
            .is_some_and(|section| section.as_object().is_none())
        {
            return Err(RemoveError::Lock(LockError::FieldNotAnObject {
                field: kind.key().to_string(),
            }));
        }
    }

    // 1. The manifest, and the root entry that mirrors it. The root edit
    //    cannot refuse: its dependency sections were checked as objects
    //    above, so it never fails after the manifest has been changed.
    let mut to_drop: Vec<String> = Vec::new();
    for name in names {
        let kinds = manifest.remove_dep_everywhere(name)?;
        if kinds.is_empty() {
            removal.absent.push(name.clone());
            continue;
        }
        removal.removed.push(name.clone());
        to_drop.push(name.clone());
    }

    // The root entry repeats the manifest's dependency maps; drop the names
    // from the same maps there, which is what npm's shrinkwrap does when it
    // writes the root from the manifest.
    {
        let mut root = lock.root_mut()?;
        for name in &to_drop {
            for kind in DepKind::ALL {
                root.remove_dep(kind, name)?;
            }
        }
    }

    // Nothing to do: npm's uninstall of a name that is not a dependency
    // leaves the lockfile alone, and pruning here would quietly drop any
    // entry that was *already* unreachable before this call.
    if to_drop.is_empty() {
        return Ok(removal);
    }

    // 2. Rebuild the tree and drop what is no longer reachable. A name that
    //    was only ever a transitive dependency is not reachable once its
    //    dependents go, so this covers a removal that never touched the
    //    manifest too.
    let graph = Graph::build(lock)?;
    let live = graph.reachable();
    let mut pruned: Vec<String> = Vec::new();
    for index in 0..graph.keys.len() {
        if index == graph.root || live.contains(&index) {
            continue;
        }
        pruned.push(graph.keys[index].clone());
    }
    for key in &pruned {
        lock.remove(key);
    }

    // 3. Recompute the flags for what survives.
    let graph = Graph::build(lock)?;
    let live = graph.reachable();
    let flags = graph.calc_flags(&live);
    for (index, key) in graph.keys.iter().enumerate() {
        if index == graph.root || !live.contains(&index) {
            continue;
        }
        let Some(mut entry) = lock.get_mut(key) else {
            continue;
        };
        let want = flags[index];
        // npm's writer rule (`metaFromNode`), exactly: an extraneous node
        // gets that flag alone; otherwise `dev` and `optional` are
        // independent, `devOptional` is written only when neither of those
        // is, and `peer` stands on its own.
        let (dev, optional, dev_optional, peer) = if want.extraneous {
            (false, false, false, false)
        } else {
            (
                want.dev,
                want.optional,
                want.dev_optional && !want.dev && !want.optional,
                want.peer,
            )
        };
        entry.set_flag(Flag::Extraneous, want.extraneous)?;
        entry.set_flag(Flag::Dev, dev)?;
        entry.set_flag(Flag::Optional, optional)?;
        entry.set_flag(Flag::DevOptional, dev_optional)?;
        entry.set_flag(Flag::Peer, peer)?;
    }

    removal.pruned = pruned;
    Ok(removal)
}

/// Removes `names` and writes both files, in the order that keeps a failed
/// run recoverable: the lockfile first (the manifest is the file a user
/// edits by hand, and a lockfile without its manifest entry still installs),
/// then the manifest.
///
/// Each write is atomic (temp file plus rename), so a crash between them
/// leaves one of the two files updated and the other not -- never a
/// half-written file.
///
/// # Errors
///
/// As [`remove`], plus [`LockError`] / [`ManifestError`] from the writes.
pub fn remove_and_write(
    manifest: &mut Manifest,
    lock: &mut LockDoc,
    names: &[String],
    manifest_path: &Path,
    lock_path: &Path,
) -> Result<Removal, RemoveError> {
    let removal = remove(manifest, lock, names)?;
    if removal.removed.is_empty() {
        // Nothing changed, so nothing is written: a `oam remove` of a name
        // that is not a dependency must not touch the file's bytes.
        return Ok(removal);
    }
    lock.write_atomic(lock_path)?;
    manifest.write_atomic(manifest_path)?;
    Ok(removal)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One `edit/<case>` fixture: npm's `before`/`after` for a real command.
    struct Case {
        before: &'static str,
        before_lock: &'static str,
        after: &'static str,
        after_lock: &'static str,
    }

    macro_rules! case {
        ($name:literal) => {
            Case {
                before: include_str!(concat!("../tests/fixtures/edit/", $name, "/before.json")),
                before_lock: include_str!(concat!(
                    "../tests/fixtures/edit/",
                    $name,
                    "/before.lock.json"
                )),
                after: include_str!(concat!("../tests/fixtures/edit/", $name, "/after.json")),
                after_lock: include_str!(concat!(
                    "../tests/fixtures/edit/",
                    $name,
                    "/after.lock.json"
                )),
            }
        };
    }

    /// Runs a removal over a fixture and returns the two files' bytes.
    fn run(case: &Case, names: &[&str]) -> (String, String, Removal) {
        let mut manifest = Manifest::parse(case.before.as_bytes()).unwrap();
        let mut lock = LockDoc::parse(case.before_lock.as_bytes()).unwrap();
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        let removal = remove(&mut manifest, &mut lock, &names).unwrap();
        (
            String::from_utf8(manifest.to_bytes()).unwrap(),
            String::from_utf8(lock.to_bytes()).unwrap(),
            removal,
        )
    }

    /// `npm uninstall debug`: the package and the nested duplicate only it
    /// reached both go, and the survivors are untouched.
    #[test]
    fn uninstall_matches_npm() {
        let case = case!("uninstall");
        let (manifest, lock, removal) = run(&case, &["debug"]);
        assert_eq!(manifest, case.after, "package.json");
        assert_eq!(lock, case.after_lock, "package-lock.json");
        assert_eq!(removal.removed, ["debug"]);
        assert_eq!(
            removal.pruned,
            ["node_modules/debug", "node_modules/debug/node_modules/ms"]
        );
        assert!(removal.absent.is_empty());
    }

    /// `npm uninstall ms` where `ms` is a prod dep and `semver` a dev dep:
    /// `semver` keeps its `dev: true` and the emptied `dependencies` map goes.
    #[test]
    fn uninstall_last_matches_npm() {
        let case = case!("uninstall-last");
        let (manifest, lock, removal) = run(&case, &["ms"]);
        assert_eq!(manifest, case.after, "package.json");
        assert_eq!(lock, case.after_lock, "package-lock.json");
        assert_eq!(removal.removed, ["ms"]);
        assert_eq!(removal.pruned, ["node_modules/ms"]);
    }

    /// A name that is not a dependency is reported, not an error, and the
    /// files are not touched at all.
    #[test]
    fn an_absent_name_changes_nothing() {
        let case = case!("uninstall");
        let (manifest, lock, removal) = run(&case, &["not-a-dependency"]);
        assert_eq!(manifest, case.before);
        assert_eq!(lock, case.before_lock);
        assert!(removal.removed.is_empty());
        assert!(removal.pruned.is_empty());
        assert_eq!(removal.absent, ["not-a-dependency"]);
    }

    /// A package reachable only through a dev edge becomes dev-only when the
    /// production edge that masked it goes, and vice versa. This is the flag
    /// recompute doing real work rather than echoing the input.
    #[test]
    fn flags_are_recomputed_after_a_removal() {
        let text = r#"{
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "dependencies": { "b": "^1.0.0" },
      "devDependencies": { "a": "^1.0.0" }
    },
    "node_modules/a": { "version": "1.0.0", "dependencies": { "c": "^1.0.0" } },
    "node_modules/b": { "version": "1.0.0", "dependencies": { "c": "^1.0.0" } },
    "node_modules/c": { "version": "1.0.0" }
  }
}
"#;
        let mut manifest = Manifest::parse(
            br#"{"name":"x","devDependencies":{"a":"^1.0.0"},"dependencies":{"b":"^1.0.0"}}"#,
        )
        .unwrap();
        let mut lock = LockDoc::parse(text.as_bytes()).unwrap();

        // While `b` (a production dependent) is present, `c` is neither dev
        // nor optional: it is reachable from a production chain.
        let names = vec!["b".to_string()];
        remove(&mut manifest, &mut lock, &names).unwrap();
        let c = lock.get("node_modules/c").unwrap();
        assert!(c.flag(Flag::Dev), "c is now reachable only through dev");
        assert!(!c.flag(Flag::Optional));
        assert!(
            !c.flag(Flag::DevOptional),
            "devOptional means dev OR optional, not both"
        );
        assert!(!c.flag(Flag::Peer));
        // `a` is a dev dep of the root and keeps dev.
        assert!(lock.get("node_modules/a").unwrap().flag(Flag::Dev));
        // `b` is gone, and so is its edge.
        assert!(!lock.contains("node_modules/b"));
    }

    /// An optional peer edge leaves its target extraneous; npm then writes
    /// that flag alone, suppressing the others.
    #[test]
    fn an_optional_peer_target_is_extraneous_and_alone() {
        let text = r#"{
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "dependencies": { "keep": "^1.0.0", "dropme": "^1.0.0" },
      "peerDependencies": { "react": "^19.0.0" },
      "peerDependenciesMeta": { "react": { "optional": true } }
    },
    "node_modules/keep": { "version": "1.0.0" },
    "node_modules/dropme": { "version": "1.0.0" },
    "node_modules/react": { "version": "19.0.0" }
  }
}
"#;
        let mut manifest =
            Manifest::parse(br#"{"name":"x","dependencies":{"keep":"^1.0.0","dropme":"^1.0.0"}}"#)
                .unwrap();
        let mut lock = LockDoc::parse(text.as_bytes()).unwrap();
        let names = vec!["dropme".to_string()];
        let removal = remove(&mut manifest, &mut lock, &names).unwrap();
        assert_eq!(removal.removed, ["dropme"]);
        assert_eq!(removal.pruned, ["node_modules/dropme"]);

        // The optional peer target stays extraneous, and npm writes that
        // flag alone -- so it carries none of dev / optional / peer.
        let react = lock.get("node_modules/react").unwrap();
        assert!(
            react.flag(Flag::Extraneous),
            "an optional peer target stays extraneous"
        );
        assert!(!react.flag(Flag::Dev));
        assert!(!react.flag(Flag::Optional));
        assert!(!react.flag(Flag::Peer));

        // `keep` is an ordinary production dependency and carries no flags.
        let keep = lock.get("node_modules/keep").unwrap();
        assert!(Flag::ALL.into_iter().all(|flag| !keep.flag(flag)));
    }

    /// `entry_dep_flags` is the same pass `remove` runs, exposed for the
    /// lockfile WRITER -- which cannot compute `peer` from one entry alone,
    /// because it is a property of which edges reach the node over the whole
    /// graph. Before this existed, `write_lockfile_from_tree` hardcoded
    /// `peer: false` and dropped the flag from every lockfile oam wrote.
    #[test]
    fn entry_dep_flags_names_a_peer_only_node() {
        let text = r#"{
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "dependencies": { "a": "^1.0.0" },
      "devDependencies": { "devtool": "^1.0.0" }
    },
    "node_modules/a": { "version": "1.0.0", "peerDependencies": { "react": "^19.0.0" } },
    "node_modules/react": { "version": "19.0.0" },
    "node_modules/devtool": { "version": "1.0.0" }
  }
}
"#;
        let lock = LockDoc::parse(text.as_bytes()).unwrap();
        let flags = entry_dep_flags(&lock).unwrap();
        let keys: Vec<&str> = lock.keys().collect();
        let at = |name: &str| {
            let index = keys
                .iter()
                .position(|k| *k == name)
                .unwrap_or_else(|| panic!("no key {name}"));
            flags[index]
        };

        // Only reachable through `a`'s peer edge, so `peer` alone.
        let react = at("node_modules/react");
        assert!(react.peer, "a node reached only by a peer edge is a peer");
        assert!(!react.dev && !react.optional && !react.dev_optional && !react.extraneous);

        // Reached by a production edge: no flags at all.
        let a = at("node_modules/a");
        assert_eq!(a, EntryDepFlags::default());

        // Reachable only through `devDependencies`: dev alone.
        let devtool = at("node_modules/devtool");
        assert!(devtool.dev, "a dev-only node is dev");
        assert!(!devtool.peer && !devtool.optional);

        // The root never carries flags.
        let root = at("");
        assert_eq!(root, EntryDepFlags::default());
    }

    /// A workspace is refused by name, before anything is changed.
    #[test]
    fn a_workspace_is_refused_by_name() {
        let text = r#"{
  "lockfileVersion": 3,
  "packages": {
    "": { "workspaces": ["packages/*"] },
    "node_modules/a": { "version": "1.0.0" }
  }
}
"#;
        let mut manifest =
            Manifest::parse(br#"{"name":"x","dependencies":{"a":"^1.0.0"}}"#).unwrap();
        let mut lock = LockDoc::parse(text.as_bytes()).unwrap();
        let before = String::from_utf8(lock.to_bytes()).unwrap();
        let names = vec!["a".to_string()];
        match remove(&mut manifest, &mut lock, &names) {
            Err(RemoveError::Unsupported { what }) => {
                assert!(what.contains("workspace"), "names the shape: {what}");
            }
            other => panic!("expected a workspace refusal, got {other:?}"),
        }
        assert_eq!(String::from_utf8(lock.to_bytes()).unwrap(), before);
        assert_eq!(manifest.name(), Some("x"));
    }

    /// A `file:` link entry is refused by name rather than followed.
    #[test]
    fn a_link_entry_is_refused_by_name() {
        let case = Case {
            before: r#"{"name":"x","dependencies":{"local":"file:local"}}"#,
            before_lock: include_str!("../tests/fixtures/lock/link/package-lock.json"),
            after: "",
            after_lock: "",
        };
        let mut manifest = Manifest::parse(case.before.as_bytes()).unwrap();
        let mut lock = LockDoc::parse(case.before_lock.as_bytes()).unwrap();
        let names = vec!["local".to_string()];
        match remove(&mut manifest, &mut lock, &names) {
            Err(RemoveError::Unsupported { what }) => {
                assert!(
                    what.contains("node_modules path") || what.contains("link entry"),
                    "names the shape: {what}"
                );
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// Removing a name listed in two maps at once empties both, and the root
    /// entry mirrors it.
    #[test]
    fn a_name_in_two_maps_is_removed_from_both() {
        let text = r#"{
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "dependencies": { "a": "^1.0.0" },
      "devDependencies": { "a": "^1.0.0" }
    },
    "node_modules/a": { "version": "1.0.0" }
  }
}
"#;
        let mut manifest = Manifest::parse(
            br#"{"name":"x","dependencies":{"a":"^1.0.0"},"devDependencies":{"a":"^1.0.0"}}"#,
        )
        .unwrap();
        let mut lock = LockDoc::parse(text.as_bytes()).unwrap();
        let names = vec!["a".to_string()];
        let removal = remove(&mut manifest, &mut lock, &names).unwrap();
        assert_eq!(removal.removed, ["a"]);
        assert_eq!(removal.pruned, ["node_modules/a"]);
        assert!(manifest.deps(DepKind::Prod).next().is_none());
        assert!(manifest.deps(DepKind::Dev).next().is_none());
        let root = lock.root().unwrap();
        assert!(root.deps(DepKind::Prod).next().is_none());
        assert!(root.deps(DepKind::Dev).next().is_none());
    }

    /// `remove_and_write` leaves the files alone when nothing was removed, and
    /// writes both when something was.
    #[test]
    fn writing_only_happens_when_something_changed() {
        let dir =
            std::env::temp_dir().join(format!("oam-pkg-remove-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest_path = dir.join("package.json");
        let lock_path = dir.join("package-lock.json");
        let case = case!("uninstall");
        std::fs::write(&manifest_path, case.before).unwrap();
        std::fs::write(&lock_path, case.before_lock).unwrap();

        let mut manifest = Manifest::read(&manifest_path).unwrap();
        let mut lock = LockDoc::read(&lock_path).unwrap();
        let absent = vec!["nope".to_string()];
        let removal = remove_and_write(
            &mut manifest,
            &mut lock,
            &absent,
            &manifest_path,
            &lock_path,
        )
        .unwrap();
        assert_eq!(removal.absent, ["nope"]);
        assert_eq!(
            std::fs::read_to_string(&manifest_path).unwrap(),
            case.before
        );
        assert_eq!(
            std::fs::read_to_string(&lock_path).unwrap(),
            case.before_lock
        );

        let mut manifest = Manifest::read(&manifest_path).unwrap();
        let mut lock = LockDoc::read(&lock_path).unwrap();
        let names = vec!["debug".to_string()];
        remove_and_write(&mut manifest, &mut lock, &names, &manifest_path, &lock_path).unwrap();
        assert_eq!(std::fs::read_to_string(&manifest_path).unwrap(), case.after);
        assert_eq!(
            std::fs::read_to_string(&lock_path).unwrap(),
            case.after_lock
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The lockfile key rule is the installer's (`package_name_of_key`), not
    /// "contains `node_modules/`": a workspace-style key under a real
    /// directory still passes, while `xnode_modules/y` and a `..` segment are
    /// refused.
    #[test]
    fn lockfile_keys_must_be_real_node_modules_paths() {
        // A workspace-style key with a genuine node_modules tail passes the
        // key rule (the root entry here has no `workspaces` field).
        let workspace_style = r#"{
  "lockfileVersion": 3,
  "packages": {
    "": { "dependencies": { "a": "^1.0.0" } },
    "packages/a/node_modules/x": { "version": "1.0.0" }
  }
}
"#;
        let lock = LockDoc::parse(workspace_style.as_bytes()).unwrap();
        assert!(Graph::build(&lock).is_ok());

        for bad in ["xnode_modules/y", "node_modules/../node_modules/x"] {
            let text = format!(
                r#"{{
  "lockfileVersion": 3,
  "packages": {{
    "": {{ "dependencies": {{ "a": "^1.0.0" }} }},
    "node_modules/a": {{ "version": "1.0.0" }},
    "{bad}": {{ "version": "1.0.0" }}
  }}
}}
"#
            );
            let mut manifest =
                Manifest::parse(br#"{"name":"x","dependencies":{"a":"^1.0.0"}}"#).unwrap();
            let mut lock = LockDoc::parse(text.as_bytes()).unwrap();
            let before = String::from_utf8(lock.to_bytes()).unwrap();
            let manifest_before = String::from_utf8(manifest.to_bytes()).unwrap();
            let names = vec!["a".to_string()];
            match remove(&mut manifest, &mut lock, &names) {
                Err(RemoveError::Unsupported { what }) => {
                    assert!(what.contains("node_modules path"), "names the rule: {what}");
                }
                other => panic!("{bad:?} must be refused, got {other:?}"),
            }
            assert_eq!(String::from_utf8(lock.to_bytes()).unwrap(), before);
            assert_eq!(
                String::from_utf8(manifest.to_bytes()).unwrap(),
                manifest_before
            );
        }
    }

    /// A root entry whose dependency section is not an object is refused
    /// BEFORE the manifest is edited, so a refusal leaves both unchanged.
    #[test]
    fn a_non_object_root_section_errors_before_the_manifest_changes() {
        let text = r#"{
  "lockfileVersion": 3,
  "packages": {
    "": { "dependencies": ["x"] },
    "node_modules/x": { "version": "1.0.0" }
  }
}
"#;
        let mut manifest =
            Manifest::parse(br#"{"name":"x","dependencies":{"x":"^1.0.0"}}"#).unwrap();
        let mut lock = LockDoc::parse(text.as_bytes()).unwrap();
        let manifest_before = manifest.to_bytes();
        let lock_before = lock.to_bytes();
        let names = vec!["x".to_string()];
        match remove(&mut manifest, &mut lock, &names) {
            Err(RemoveError::Lock(LockError::FieldNotAnObject { field })) => {
                assert_eq!(field, "dependencies");
            }
            other => panic!("expected a FieldNotAnObject refusal, got {other:?}"),
        }
        assert_eq!(manifest.to_bytes(), manifest_before);
        assert_eq!(lock.to_bytes(), lock_before);
    }
}
