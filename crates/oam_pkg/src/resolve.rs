//! Placing packages in a `node_modules` tree: npm's hoisting algorithm.
//!
//! This is the piece that decides *where* a package goes, and it is the one
//! where a mistake is silent. Node's module resolution stops at the first
//! `node_modules/<name>` it finds walking up from the referrer, so a package
//! placed one level too deep is not an error -- it is a different version
//! being loaded at runtime. Everything here is therefore written to be
//! checkable: the tree is a plain value, placement is a function of it, and
//! the tests assert the resulting *shape* rather than only the versions.
//!
//! # The algorithm
//!
//! npm's, from arborist's `place-dep.js` and `can-place-dep.js`. It is
//! "maximally naive" deduplication, and npm has shipped it since v3:
//!
//! 1. Start from the root and walk its dependencies.
//! 2. For each dependency edge that is missing or invalid, get a node to
//!    satisfy it -- an existing node that already satisfies it, else a freshly
//!    picked version.
//! 3. Try to place that node at the **deepest** target it could nest in
//!    (`deepest_nesting_target`), then walk *up* toward the root, checking
//!    each target with `can_place` and keeping the LAST non-conflicting target
//!    (the walk stops at the first `Conflict`) -- so the placement is the
//!    *shallowest* legal slot. Both are private: the algorithm is the
//!    module's, not its API.
//! 4. Whatever is placed, walk its own dependencies too.
//!
//! Walking up to the shallowest legal slot is what hoists: a dependency shared
//! by two packages lands at the root if it can. The consequence worth stating is
//! that this favours *higher versions at higher levels* over maximum
//! deduplication -- for
//!
//! ```text
//! root -> (a@1, b@2)
//! a    -> (b@1)
//! ```
//!
//! the root's `b@2` is placed first (it is the shallower edge), so `a`'s
//! `b@1` cannot go at the top and is nested instead. The result is a top-level
//! `b@2` plus `a -> b@1`, not the more deduped `root -> (a@1, b@1)` with `b@2`
//! pushed down to satisfy only the root. That is not a bug to fix; it is the
//! specified behaviour, and a resolver that "improves" it writes lockfiles npm
//! would not. The `a_conflicting_transitive_dependency_is_nested` test in this
//! module's `tests` asserts exactly this shape.
//!
//! # What is refused
//!
//! * **Workspaces** and **`file:`/link dependencies**: keyed by a directory
//!   rather than a `node_modules` path, so the tree this module builds cannot
//!   represent them. Refused by name, before anything is placed.
//! * **Git and remote-tarball specs**: not registry packages.
//! * **Peer dependencies are placed, as npm places them.** A peer edge is
//!   resolved like any other -- it is not skipped -- so a package that peers
//!   on a version gets one in the tree. What is modelled: a peer is placed at
//!   or ABOVE its dependent (a peer cannot go inside the node that peers on
//!   it, so the placement walk climbs past any ancestor that peers on the same
//!   name), and an optional peer
//!   (`peerDependenciesMeta: {optional: true}`) is a constraint the tree may
//!   leave unsatisfied rather than a hard requirement -- and one this
//!   resolver never fetches a provider for: like npm's `#problemEdges`, a
//!   missing optional peer is skipped. An optional peer only ever LINKS to a
//!   provider already in scope: a satisfying one satisfies the edge, and a
//!   present but incompatible one is given up on (oam is deliberately lenient
//!   here -- npm 11 exits with `ERESOLVE` on that graph). The edge still
//!   constrains placement -- a package is not hoisted past a dependent that
//!   option-peers on a different version -- and still counts as a peer edge
//!   for [`crate::remove`]'s flag computation.
//!
//!   What is NOT modelled, and is the remainder of npm's peer story: the
//!   co-placement of a whole *peer set* (npm places a dependent together with
//!   every one of its peers as one unit, which changes the shape on graphs
//!   where several packages share a peer), and `override`/`--force` conflict
//!   resolution. A required peer that nothing can satisfy is a named
//!   [`ResolveError::NoMatch`] rather than npm's `ERESOLVE` classification,
//!   and the message names the package and range but not every requester.
//!   Conflict-free peer graphs -- the overwhelming majority -- resolve
//!   identically; a graph whose peers genuinely disagree is refused rather
//!   than approximated.
//! * **`overrides`, `bundleDependencies` placement, `audit`, `preferDedupe`,
//!   and the `nested`/`shallow` install strategies**: not modelled. The
//!   hoisted strategy is the only one.
//!
//! # What it does not do
//!
//! It does not fetch. A [`ManifestSource`] supplies packuments, so the whole
//! resolver runs in a test with an in-memory map and in production with the
//! registry client -- and the placement logic is exercised without a socket.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::pick::{EngineEnv, PickError, pick};
use crate::semver::{Options, Range, Version};
use crate::spec::{Spec, SpecKind};

/// The hoisted `node_modules` directory name, as npm spells it everywhere.
pub const NODE_MODULES: &str = "node_modules";

// ── Errors ──────────────────────────────────────────────────────────────

/// Why resolution could not produce a tree.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    /// A shape this resolver does not model. Nothing is placed when this is
    /// returned.
    #[error("cannot resolve this project: {what}")]
    Unsupported {
        /// What was found, named for a reader who has to act on it.
        what: String,
    },
    /// A dependency's specifier is not one this resolver can satisfy.
    #[error("{name}@{spec}: {reason}")]
    UnsupportedSpec {
        /// The dependency name.
        name: String,
        /// The spec as written in the manifest.
        spec: String,
        /// Why it cannot be resolved.
        reason: String,
    },
    /// The source could not produce a packument.
    #[error("could not read the registry entry for {name}: {reason}")]
    Source {
        /// The package name.
        name: String,
        /// What the source reported.
        reason: String,
    },
    /// No version of the package satisfies the request.
    #[error("no matching version found for {name}@{spec}")]
    NoMatch {
        /// The dependency name.
        name: String,
        /// The spec as written.
        spec: String,
    },
    /// The dependency graph is too deep, or a package depends on itself in a
    /// way that cannot be nested. A cycle through `node_modules` is legal (a
    /// package may depend on a different version of itself); an unbounded one
    /// is not, and is reported rather than looped on.
    #[error("dependency nesting is too deep at {name} (limit {limit} levels)")]
    TooDeep {
        /// The package the walk was at.
        name: String,
        /// The nesting limit that was hit.
        limit: usize,
    },
}

/// How deep `node_modules` nesting may go before the resolver gives up.
///
/// A legitimate tree nests a few levels (a package with a conflicting
/// transitive dependency). A cycle that nests without bound is a bug in the
/// resolution, and this turns it into an error instead of a hang.
const MAX_DEPTH: usize = 64;

// ── The source of manifests ─────────────────────────────────────────────

/// Where a packument comes from.
///
/// A trait so the resolver has no opinion about the network: the tests use a
/// map, `oam add` uses the registry client. Both go through [`pick`], so the
/// version choice is the same either way.
pub trait ManifestSource {
    /// The packument of `name`, or an error naming why not.
    fn packument(&mut self, name: &str) -> Result<Value, ResolveError>;
}

/// One published version for [`MapSource::publish_full`]: `(version,
/// dependencies, peers)`, each dependency `(name, range)` and each peer
/// `(name, range, optional)`.
pub type VersionRecord<'a> = (
    &'a str,
    &'a [(&'a str, &'a str)],
    &'a [(&'a str, &'a str, bool)],
);

/// A source backed by a map, for tests and for a caller that already fetched
/// what it needs.
#[derive(Debug, Default)]
pub struct MapSource {
    packuments: BTreeMap<String, Value>,
}

impl MapSource {
    /// An empty source.
    pub fn new() -> MapSource {
        MapSource::default()
    }

    /// Adds a packument (the parsed JSON a registry serves).
    pub fn insert(&mut self, name: &str, packument: Value) -> &mut Self {
        self.packuments.insert(name.to_owned(), packument);
        self
    }

    /// Builds a packument from `(version, dependencies)` pairs, which is what
    /// every test in this module needs and what a registry serves in
    /// miniature.
    ///
    /// Dependencies only, so a package with `peerDependencies` -- which is
    /// most of what the peer tests need -- is built with [`Self::publish_full`]
    /// instead. This is the convenience wrapper, not the only way in.
    pub fn publish(&mut self, name: &str, versions: &[(&str, &[(&str, &str)])]) -> &mut Self {
        // No peers: an empty peer slice of the right element type. The
        // annotation is load-bearing -- `&[]` alone infers the wrong element
        // type and `publish_full` refuses it.
        let no_peers: &[(&str, &str, bool)] = &[];
        let shared: Vec<VersionRecord<'_>> = versions
            .iter()
            .map(|(version, deps)| (*version, *deps, no_peers))
            .collect();
        self.publish_full(name, &shared)
    }

    /// Builds a packument from full version records: `(version, dependencies,
    /// peers)`, where each peer is `(name, range, optional)`. `optional` is
    /// what lands in `peerDependenciesMeta` (`{"^18": optional}` becomes
    /// `{"react": "^18"}` in `peerDependencies` plus
    /// `{"react": {"optional": true}}` in `peerDependenciesMeta`), so a test
    /// can express both peer kinds and the resolver cannot special-case one.
    pub fn publish_full(&mut self, name: &str, versions: &[VersionRecord<'_>]) -> &mut Self {
        let mut map = serde_json::Map::new();
        for (version, deps, peers) in versions {
            let mut manifest = serde_json::Map::new();
            manifest.insert("name".to_owned(), Value::String(name.to_owned()));
            manifest.insert("version".to_owned(), Value::String((*version).to_owned()));
            if !deps.is_empty() {
                let mut dependencies = serde_json::Map::new();
                for (dep, range) in *deps {
                    dependencies.insert((*dep).to_owned(), Value::String((*range).to_owned()));
                }
                manifest.insert("dependencies".to_owned(), Value::Object(dependencies));
            }
            if !peers.is_empty() {
                let mut peer_dependencies = serde_json::Map::new();
                let mut meta = serde_json::Map::new();
                for (peer, range, optional) in *peers {
                    peer_dependencies
                        .insert((*peer).to_owned(), Value::String((*range).to_owned()));
                    if *optional {
                        meta.insert((*peer).to_owned(), serde_json::json!({ "optional": true }));
                    }
                }
                manifest.insert(
                    "peerDependencies".to_owned(),
                    Value::Object(peer_dependencies),
                );
                if !meta.is_empty() {
                    manifest.insert("peerDependenciesMeta".to_owned(), Value::Object(meta));
                }
            }
            manifest.insert(
                "dist".to_owned(),
                serde_json::json!({
                    "tarball": format!("https://registry.example.test/{name}/-/{name}-{version}.tgz"),
                    "integrity": format!("sha512-{name}-{version}"),
                }),
            );
            map.insert((*version).to_owned(), Value::Object(manifest));
        }
        let packument = serde_json::json!({
            "name": name,
            "dist-tags": { "latest": versions.last().map(|(v, _, _)| *v).unwrap_or("0.0.0") },
            "versions": Value::Object(map),
        });
        self.insert(name, packument)
    }
}

impl ManifestSource for MapSource {
    fn packument(&mut self, name: &str) -> Result<Value, ResolveError> {
        self.packuments
            .get(name)
            .cloned()
            .ok_or_else(|| ResolveError::Source {
                name: name.to_owned(),
                reason: "no such package in this source".to_owned(),
            })
    }
}

// ── The tree ────────────────────────────────────────────────────────────

/// The kind of a dependency edge, as [`crate::remove`] models it: npm's load
/// order, where the last kind loaded for a name wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EdgeKind {
    /// `peerDependencies`, not marked optional in `peerDependenciesMeta`.
    ///
    /// A required peer is a hard requirement: if nothing in the tree satisfies
    /// it, resolution fails rather than producing a tree that resolves wrong
    /// at runtime.
    Peer,
    /// `peerDependencies` marked `{ "optional": true }` in
    /// `peerDependenciesMeta`.
    ///
    /// An optional peer is a constraint, not a requirement (npm's
    /// `Edge#peerOptional`): it never places a node of its own. A provider
    /// already in scope that satisfies the range satisfies the edge; with no
    /// provider in scope the edge is left unsatisfied without fetching one,
    /// exactly as npm does (`#problemEdges` skips a missing `peerOptional`
    /// edge unless it was explicitly requested); a provider that is present
    /// but incompatible is given up on -- oam is deliberately lenient there,
    /// where npm 11 exits `ERESOLVE`. The edge still constrains placement --
    /// a package is not hoisted past a dependent that option-peers on a
    /// different version -- and still counts as a peer edge for
    /// [`crate::remove`]'s flag computation.
    PeerOptional,
    /// `dependencies`.
    Prod,
    /// `optionalDependencies`.
    Optional,
    /// `devDependencies`, loaded only for a top node.
    Dev,
}

impl EdgeKind {
    /// Whether this is a peer edge, npm's `Edge#peer`: true for both a
    /// required and an optional peer. Everywhere npm asks "is this a peer
    /// edge" -- the placement guards, the nesting walk, the flag computation
    /// -- both kinds answer the same way, which is why the distinction is
    /// carried here rather than folded into a bool.
    pub fn is_peer(self) -> bool {
        matches!(self, EdgeKind::Peer | EdgeKind::PeerOptional)
    }
}

/// One dependency edge out of a node.
#[derive(Debug, Clone)]
pub struct Edge {
    /// The dependency name.
    pub name: String,
    /// The spec as written (`^1.2.0`, `latest`, a URL).
    pub spec: String,
    /// The range the spec parsed to, when it was a registry range.
    pub range: Option<Range>,
    /// Which dependency map it came from.
    pub kind: EdgeKind,
    /// The node that satisfies it, once resolved.
    pub to: Option<usize>,
    /// The node the edge is out of.
    pub from: usize,
}

impl Edge {
    /// Whether `node` satisfies this edge's range.
    ///
    /// An edge whose spec is not a range (a tag, a URL) has nothing to check
    /// here; npm treats a non-range spec as satisfiable by whatever it picked,
    /// and the version was chosen from that spec in the first place.
    pub fn satisfied_by(&self, node: &Node) -> bool {
        match &self.range {
            Some(range) => range.satisfied_by(&node.version),
            None => true,
        }
    }
}

/// A placed package.
#[derive(Debug, Clone)]
pub struct Node {
    /// The package name.
    pub name: String,
    /// The version placed.
    pub version: Version,
    /// The manifest the registry served for this version.
    pub manifest: Value,
    /// `dist.tarball`.
    pub resolved: Option<String>,
    /// `dist.integrity`.
    pub integrity: Option<String>,
    /// The parent in the `node_modules` tree, `None` for the root.
    pub parent: Option<usize>,
    /// Children by name.
    pub children: BTreeMap<String, usize>,
    /// Outgoing dependency edges by name.
    pub edges_out: BTreeMap<String, Edge>,
    /// Whether this is the project root.
    pub is_root: bool,
    /// Whether this node was placed to satisfy an edge from a dev dependency.
    pub dev: bool,
    /// Whether this node was placed to satisfy an optional edge.
    pub optional: bool,
}

impl Node {
    /// The `packages` key this node lives under: `""` for the root,
    /// `node_modules/<name>`, or nested.
    pub fn key(&self, nodes: &[Node]) -> String {
        match self.parent {
            None => String::new(),
            Some(parent) => {
                let base = nodes[parent].key(nodes);
                if base.is_empty() {
                    format!("{NODE_MODULES}/{}", self.name)
                } else {
                    format!("{base}/{NODE_MODULES}/{}", self.name)
                }
            }
        }
    }

    /// How many `node_modules` levels down this node is.
    pub fn depth(&self, nodes: &[Node]) -> usize {
        match self.parent {
            None => 0,
            Some(parent) => nodes[parent].depth(nodes) + 1,
        }
    }

    /// Whether this node's own `devDependencies` are loaded: only a top node's
    /// are, which is npm's `isTop` rule.
    pub fn is_top(&self) -> bool {
        self.is_root || self.parent.is_none()
    }
}

/// What a placement check decided, npm's `OK` / `REPLACE` / `KEEP` /
/// `CONFLICT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// Nothing is there; the node can be added.
    Ok,
    /// Something is there and the new node replaces it.
    Replace,
    /// Something satisfying is already there; nothing to do.
    Keep,
    /// The node cannot go here.
    Conflict,
}

/// A dependency edge the resolver skipped because its spec is not one it can model.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Skipped {
    /// The package (or project root name) whose manifest declared the dependency.
    pub requester: String,
    /// The dependency name.
    pub name: String,
    /// The spec as written.
    pub spec: String,
    /// Why it cannot be resolved.
    pub reason: String,
}

/// The resolved tree.
#[derive(Debug)]
pub struct Tree {
    /// Every node, the root at index 0.
    pub nodes: Vec<Node>,
    /// Transitive dependency specs this resolver could not model, recorded
    /// during resolve rather than silently dropped. Root specs are still
    /// refused by `load_root_edges`, so nothing here comes from the project's
    /// own manifest.
    pub skipped: Vec<Skipped>,
}

impl Tree {
    /// The root node.
    pub fn root(&self) -> &Node {
        &self.nodes[0]
    }

    /// The indices reachable from the root: the nodes actually in the tree.
    ///
    /// A detached node stays in `nodes` so indices remain valid, so liveness
    /// has to be computed rather than assumed -- otherwise a replaced node
    /// would still be given a lockfile key.
    pub fn live(&self) -> BTreeSet<usize> {
        let mut live = BTreeSet::new();
        let mut stack = vec![0usize];
        while let Some(index) = stack.pop() {
            if !live.insert(index) {
                continue;
            }
            for child in self.nodes[index].children.values() {
                stack.push(*child);
            }
        }
        live
    }

    /// Each live node's `packages` key paired with its index, in parent-before-
    /// child order: the root first, then by `node_modules` depth, then by key
    /// text. This is the tree's iteration order, NOT npm's lockfile key order
    /// -- the file order is `lockdoc`'s flat collation, and a nested duplicate
    /// can precede its hoisted copy there.
    ///
    /// This is what a writer should iterate: liveness is computed once and no
    /// [`Self::at_key`] lookup per key is needed.
    pub fn live_keys(&self) -> Vec<(String, usize)> {
        let live = self.live();
        let mut keys: Vec<(String, usize)> = live
            .iter()
            .map(|&i| (self.nodes[i].key(&self.nodes), i))
            .collect();
        keys.sort_by(|a, b| {
            let depth = |k: &str| k.matches(NODE_MODULES).count();
            depth(&a.0).cmp(&depth(&b.0)).then_with(|| a.0.cmp(&b.0))
        });
        keys
    }

    /// The `packages` keys of the tree in [`Self::live_keys`] order: root
    /// first, then by depth, then by key text (a parent before its nested
    /// children). This is the tree's iteration order, not the lockfile's flat
    /// collation -- a writer that needs the node index should use [`Self::live_keys`].
    pub fn keys(&self) -> Vec<String> {
        self.live_keys().into_iter().map(|(k, _)| k).collect()
    }

    /// The index of the node at `key`, if the tree has one.
    pub fn at_key(&self, key: &str) -> Option<usize> {
        let live = self.live();
        live.into_iter()
            .find(|&i| self.nodes[i].key(&self.nodes) == key)
    }

    /// Resolves `name` from `from`, the way Node does: this node's children,
    /// then the parent's, walking up to the root.
    ///
    /// This is Node's module-resolution algorithm and belongs on the tree, not
    /// on the resolver: it is what a *runtime* would do, which is why a wrong
    /// placement is a silent bug rather than an install error. Tests assert
    /// against it directly for that reason.
    pub fn resolve_name(&self, from: usize, name: &str) -> Option<usize> {
        let mut node = from;
        loop {
            if let Some(&child) = self.nodes[node].children.get(name) {
                return Some(child);
            }
            node = self.nodes[node].parent?;
        }
    }
}

// ── The resolver ────────────────────────────────────────────────────────

/// What the root project asks for.
#[derive(Debug, Clone, Default)]
pub struct RootManifest {
    /// `name`.
    pub name: Option<String>,
    /// `version`.
    pub version: Option<String>,
    /// The four dependency maps, as written.
    pub dependencies: Vec<(String, String)>,
    /// `devDependencies`.
    pub dev_dependencies: Vec<(String, String)>,
    /// `optionalDependencies`.
    pub optional_dependencies: Vec<(String, String)>,
    /// `peerDependencies`.
    pub peer_dependencies: Vec<(String, String)>,
    /// `peerDependenciesMeta.<name>.optional == true`: the root's peer edges
    /// for these names are [`EdgeKind::PeerOptional`] (npm's
    /// `Edge#peerOptional`), never fetched on their own.
    pub optional_peers: BTreeSet<String>,
}

impl RootManifest {
    /// Reads the four maps out of a `package.json` value.
    ///
    /// Refuses workspaces and non-registry specs by name: this resolver models
    /// registry dependencies in a hoisted tree, and nothing else.
    pub fn from_manifest(manifest: &Value) -> Result<RootManifest, ResolveError> {
        let map = manifest
            .as_object()
            .ok_or_else(|| ResolveError::Unsupported {
                what: "package.json is not a JSON object".to_owned(),
            })?;
        if map.get("workspaces").is_some() {
            return Err(ResolveError::Unsupported {
                what: "package.json declares workspaces, which this resolver does not model \
                       (a member is keyed by its directory, not a node_modules path)"
                    .to_owned(),
            });
        }
        let deps = |key: &str| -> Vec<(String, String)> {
            map.get(key)
                .and_then(Value::as_object)
                .map(|deps| {
                    deps.iter()
                        .map(|(name, spec)| {
                            (name.clone(), spec.as_str().unwrap_or_default().to_owned())
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        // Which peer names are optional is the same reading the resolver's
        // `load_edges` and the removal flag walk use (`entry::optional_peer`):
        // only an object `peerDependenciesMeta.<name>` with boolean
        // `optional: true` counts, and a name the peer map does not list has
        // no peer edge to soften.
        let peer_meta = map.get("peerDependenciesMeta");
        let peer_dependencies = deps("peerDependencies");
        let optional_peers = peer_dependencies
            .iter()
            .map(|(name, _)| name.clone())
            .filter(|name| crate::entry::optional_peer(peer_meta, name))
            .collect();
        Ok(RootManifest {
            name: map.get("name").and_then(Value::as_str).map(str::to_owned),
            version: map
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_owned),
            dependencies: deps("dependencies"),
            dev_dependencies: deps("devDependencies"),
            optional_dependencies: deps("optionalDependencies"),
            peer_dependencies,
            optional_peers,
        })
    }
}

/// One lockfile version the resolver may reuse instead of re-picking it.
///
/// A pin built from a lockfile entry carries the manifest rebuilt from that
/// entry ([`Pin::manifest`]), which is all [`node_from_manifest`] and
/// `load_edges` read: a satisfying pin is then reused with NO packument
/// fetch. A bare `name@version` pin has no manifest; reusing it still asks
/// the source for the packument, because the registry's `versions[version]`
/// is where the manifest comes from.
#[derive(Debug, Clone, PartialEq)]
pub struct Pin {
    /// The package name.
    pub name: String,
    /// The pinned version, as the lockfile spells it.
    pub version: String,
    /// The manifest rebuilt from the lockfile entry, when its fields were
    /// enough to rebuild one (a registry entry with `resolved`). `None` for a
    /// bare pin.
    pub manifest: Option<Value>,
}

impl Pin {
    /// A bare `name@version` pin with no manifest: the resolver fetches the
    /// packument to reuse it.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Pin {
        Pin {
            name: name.into(),
            version: version.into(),
            manifest: None,
        }
    }

    /// A pin that carries the manifest rebuilt from its lockfile entry.
    pub fn with_manifest(
        name: impl Into<String>,
        version: impl Into<String>,
        manifest: Value,
    ) -> Pin {
        Pin {
            name: name.into(),
            version: version.into(),
            manifest: Some(manifest),
        }
    }
}

/// Resolves `root`'s dependencies into a hoisted tree.
///
/// The tree starts empty (the root only) and is grown: each dependency edge
/// that nothing satisfies gets a node placed at the shallowest legal spot, and
/// that node's own dependencies are then resolved. `existing` supplies the
/// lockfile pins the caller already knows about, so a version already pinned
/// in the tree is reused rather than re-picked, which is what keeps `oam add`
/// from churning the whole lockfile -- and when a pin carries the manifest
/// rebuilt from its lockfile entry, the registry is not asked about that
/// package at all.
///
/// `explicit` names the dependencies the user asked for by name (`oam add
/// foo`). npm calls this `explicitRequest`, and it is what decides `REPLACE`
/// over `KEEP` when a satisfying version is already there: `oam add foo@2`
/// with `foo@1` in the tree must move to 2, while a transitive edge that is
/// already satisfied must be left alone. Passing every root dependency as
/// explicit is not the same thing and is the reason this is a parameter
/// rather than a constant.
///
/// # Errors
///
/// [`ResolveError::Unsupported`] for a shape this resolver does not model,
/// [`ResolveError::UnsupportedSpec`] for a dependency spec that is not a
/// registry range, tag or version, and [`ResolveError::NoMatch`] when nothing
/// the source offers satisfies a range.
pub fn resolve(
    root: &RootManifest,
    source: &mut dyn ManifestSource,
    env: &EngineEnv,
    existing: &[Pin],
    explicit: &[String],
) -> Result<Tree, ResolveError> {
    let mut resolver = Resolver {
        tree: Tree {
            nodes: vec![Node {
                name: root.name.clone().unwrap_or_else(|| "root".to_owned()),
                version: Version::parse_loose(root.version.as_deref().unwrap_or("0.0.0"))
                    .unwrap_or_else(|_| Version::parse("0.0.0").expect("valid")),
                manifest: Value::Object(serde_json::Map::new()),
                resolved: None,
                integrity: None,
                parent: None,
                children: BTreeMap::new(),
                edges_out: BTreeMap::new(),
                is_root: true,
                dev: false,
                optional: false,
            }],
            skipped: Vec::new(),
        },
        source,
        env: env.clone(),
        // The lockfile's pins, so a satisfying pin is reused instead of
        // re-picked (and, with a manifest, without a packument fetch).
        existing: existing.to_vec(),
        // The names the user asked for, which decide REPLACE over KEEP.
        explicit: explicit.iter().cloned().collect(),
        // Nothing given up on yet.
        given_up: BTreeSet::new(),
        // Nothing skipped yet.
        skipped: Vec::new(),
    };

    resolver.load_root_edges(root)?;
    resolver.build()?;
    let mut skipped = std::mem::take(&mut resolver.skipped);
    skipped.sort();
    skipped.dedup();
    resolver.tree.skipped = skipped;
    Ok(resolver.tree)
}

/// The resolver's working state.
struct Resolver<'a> {
    tree: Tree,
    source: &'a mut dyn ManifestSource,
    env: EngineEnv,
    /// The lockfile pins the caller supplied.
    existing: Vec<Pin>,
    /// The dependency names the user asked for by name (`oam add foo`), which
    /// is npm's `explicitRequest`.
    explicit: BTreeSet<String>,
    /// The `(edge source, name)` pairs that are optional peers this tree
    /// cannot satisfy right now, so the fixpoint stops re-offering them.
    /// Without this, `build` would spin forever: `place` returns `None` for
    /// such an edge every time, and `next_problem_edge` would keep selecting
    /// it because it is still unsatisfied. Cleared whenever a placement
    /// changes the tree, so the edge is retried against the new shape.
    given_up: BTreeSet<(usize, String)>,
    /// Transitive edge specs that could not be modelled, moved into
    /// [`Tree::skipped`] when `resolve` finishes.
    skipped: Vec<Skipped>,
}

impl Resolver<'_> {
    /// The root's outgoing edges, from its four dependency maps.
    fn load_root_edges(&mut self, root: &RootManifest) -> Result<(), ResolveError> {
        let mut edges: BTreeMap<String, Edge> = BTreeMap::new();
        // npm's load order: peer, prod, optional, dev -- the last loaded wins,
        // which is why a name in both `dependencies` and `devDependencies`
        // ends up a dev edge.
        let groups = [
            (&root.peer_dependencies, EdgeKind::Peer),
            (&root.dependencies, EdgeKind::Prod),
            (&root.optional_dependencies, EdgeKind::Optional),
            (&root.dev_dependencies, EdgeKind::Dev),
        ];
        for (deps, kind) in groups {
            for (name, spec) in deps {
                // A root peer the manifest marks `optional` in
                // `peerDependenciesMeta` is a constraint, not a request
                // (npm's `Edge#peerOptional`): never fetched on its own,
                // linked to an in-scope provider that satisfies it, given up
                // on otherwise. The named dependency groups still win over
                // the peer group for the same name, so an optional peer also
                // listed in `dependencies` stays a hard edge.
                let kind_here = if kind == EdgeKind::Peer && root.optional_peers.contains(name) {
                    EdgeKind::PeerOptional
                } else {
                    kind
                };
                let edge = make_edge(0, name, spec, kind_here)?;
                edges.insert(name.clone(), edge);
            }
        }
        for edge in edges.values() {
            self.tree.nodes[0]
                .edges_out
                .insert(edge.name.clone(), edge.clone());
        }
        Ok(())
    }

    /// Resolves every unsatisfied edge in the tree, to a fixpoint.
    ///
    /// npm drives this with a queue that it re-seeds whenever a placement
    /// invalidates an edge (`build-ideal-tree.js`'s `#depsQueue` plus the
    /// re-queue in the `OK`/`REPLACE` branches). A fixpoint over the same
    /// predicate is the same computation with the bookkeeping removed: keep
    /// taking the shallowest, alphabetically-first node that has an
    /// unsatisfied edge and satisfy it, until none is left. Each step either
    /// points an edge at a satisfying node or adds one, and a `REPLACE` only
    /// happens for a version at least as new, so this terminates.
    ///
    /// The depth-then-name order matters for the *shape*: npm sorts its queue
    /// that way so that physically shallower deps are decided first, which is
    /// what makes the result deterministic between runs. A different order can
    /// place the same versions at different depths.
    ///
    /// Any placement that inserts or replaces a node (changes the tree's
    /// shape) clears `given_up`, so an optional peer given up on earlier is
    /// retried against the new shape: another placement may have freed the
    /// slot it needed. A `Keep` (an edge merely pointed at a node already in
    /// place) does not clear it -- the shape did not change, and clearing on
    /// every `Keep` would re-attempt an unplaceable optional peer after each
    /// of N placements. This terminates because a re-give-up only happens
    /// after a shape change, so every loop iteration either changes the tree
    /// or ends the fixpoint.
    fn build(&mut self) -> Result<(), ResolveError> {
        loop {
            let Some((from, name)) = self.next_problem_edge()? else {
                return Ok(());
            };
            let edge = self.tree.nodes[from].edges_out[&name].clone();
            let (placed, tree_changed) = self.place(&edge)?;
            if tree_changed {
                // The tree changed shape, so an optional peer given up on
                // earlier is retried against the new tree.
                self.given_up.clear();
            }
            // A `Keep` that pointed at nothing would loop forever; `place`
            // always sets the target on both paths, so this cannot happen, but
            // the check turns a future bug into a clear error rather than a
            // hang.
            //
            // The one legitimate `None`: an optional peer this tree cannot
            // place was given up on inside `place` (recorded in `given_up`),
            // and `next_problem_edge` will not offer it again -- so it must
            // not be turned into a `NoMatch` here either.
            if placed.is_none()
                && !self.satisfied_in_scope(&edge)
                && !self.given_up.contains(&(edge.from, edge.name.clone()))
            {
                return Err(ResolveError::NoMatch {
                    name: edge.name.clone(),
                    spec: edge.spec.clone(),
                });
            }
        }
    }

    /// Records that `edge` is an optional peer this tree cannot satisfy for
    /// now, so the fixpoint stops offering it. Returns whether it was newly
    /// recorded, which is what tells a caller that the fixpoint genuinely moved.
    ///
    /// Keyed by the edge's source and name, because that pair is exactly what
    /// `next_problem_edge` and `build` index by. The record lasts only until
    /// the next placement: `build` clears `given_up` whenever the tree changes
    /// shape, so a node that could not place earlier is retried once another
    /// placement may have opened a slot for it.
    fn give_up_on_optional_peer(&mut self, edge: &Edge) -> bool {
        self.given_up.insert((edge.from, edge.name.clone()))
    }

    /// The shallowest, alphabetically-first node with an edge nothing
    /// satisfies.
    ///
    /// `None` when every edge is satisfied, which is the fixpoint. Only live
    /// nodes are considered: a detached node's edges are not the tree's
    /// problem, and re-resolving them would resurrect what was just replaced.
    fn next_problem_edge(&self) -> Result<Option<(usize, String)>, ResolveError> {
        let live = self.tree.live();
        let mut candidates: Vec<(usize, String)> = Vec::new();
        for &index in &live {
            for (name, edge) in &self.tree.nodes[index].edges_out {
                // An optional peer this tree could not place is settled: it is
                // deliberately left out, not still owed.
                if self.given_up.contains(&(index, name.clone())) {
                    continue;
                }
                if edge.to.is_none_or(|to| !live.contains(&to)) || !self.satisfied_in_scope(edge) {
                    candidates.push((index, name.clone()));
                }
            }
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        // Shallowest first, then by name: npm's DepsQueue pops the physically
        // shallower dep first, because it constrains what the deeper ones can
        // do. The tie-break on name is what makes the shape reproducible.
        let depth_of = |index: usize| self.tree.nodes[index].depth(&self.tree.nodes);
        candidates.sort_by(|a, b| {
            depth_of(a.0)
                .cmp(&depth_of(b.0))
                .then_with(|| a.1.cmp(&b.1))
        });
        let (from, name) = candidates.remove(0);
        let depth = depth_of(from);
        if depth > MAX_DEPTH {
            return Err(ResolveError::TooDeep {
                name: self.tree.nodes[from].name.clone(),
                limit: MAX_DEPTH,
            });
        }
        Ok(Some((from, name)))
    }

    /// Whether some node in scope for `edge` already satisfies it.
    fn satisfied_in_scope(&self, edge: &Edge) -> bool {
        match self.tree.resolve_name(edge.from, &edge.name) {
            Some(index) => edge.satisfied_by(&self.tree.nodes[index]),
            None => false,
        }
    }

    /// npm's `deepestNestingTarget`: the deepest place `name` could go from
    /// `start`, which stops at the root or at the first ancestor that does not
    /// have a *peer* edge on the name.
    ///
    /// With peers unplaced, this is `start` itself whenever `start` has a
    /// parent -- the loop returns at the first ancestor without a peer edge,
    /// and `start` has none unless its own manifest peers on its own name.
    fn deepest_nesting_target(&self, start: usize, name: &str) -> usize {
        let mut node = start;
        loop {
            let is_root = self.tree.nodes[node].is_root;
            let has_parent = self.tree.nodes[node].parent.is_some();
            if is_root || !has_parent {
                return node;
            }
            let peers = self.tree.nodes[node]
                .edges_out
                .get(name)
                .is_some_and(|e| e.kind.is_peer());
            if !peers {
                return node;
            }
            match self.tree.nodes[node].parent {
                Some(parent) => node = parent,
                None => return node,
            }
        }
    }

    /// The ancestors of `target`, deepest first, ending at the root.
    fn ancestry(&self, target: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut node = Some(target);
        while let Some(index) = node {
            out.push(index);
            node = self.tree.nodes[index].parent;
        }
        out
    }

    /// Whether `dep` may replace `current`, npm's `canReplace`/`canReplaceWith`.
    ///
    /// The name must match, and every edge into `current` that comes from
    /// outside the set being replaced must be satisfied by `dep`. `overrides`
    /// are not modelled, so the override-identity check npm makes is skipped
    /// rather than approximated.
    fn can_replace(&self, current: usize, dep: &Node) -> bool {
        if self.tree.nodes[current].name != dep.name {
            return false;
        }
        // `packageName` (an alias's real name) must match too.
        let current_name = package_name(&self.tree.nodes[current].manifest);
        let dep_name = package_name(&dep.manifest);
        if current_name != dep_name {
            return false;
        }
        for (from, edge) in self.edges_into(current) {
            // An edge from the node being replaced itself, or from a node that
            // only exists because of it, is inside the replacement set and
            // does not have to be satisfied.
            if from == current || self.is_descendant_of(from, current) {
                continue;
            }
            if !edge.satisfied_by(dep) {
                return false;
            }
        }
        true
    }

    /// Every edge pointing at `node`, as `(from, edge)`.
    fn edges_into(&self, node: usize) -> Vec<(usize, Edge)> {
        let mut out = Vec::new();
        for (from, parent) in self.tree.nodes.iter().enumerate() {
            for edge in parent.edges_out.values() {
                if edge.to == Some(node) {
                    out.push((from, edge.clone()));
                }
            }
        }
        out
    }

    /// npm's `canPlaceDep`: whether `dep` can satisfy `edge` at `target`.
    fn can_place(&self, target: usize, edge: &Edge, dep: &Node, explicit: bool) -> Placement {
        let current = self.tree.nodes[target].children.get(&edge.name).copied();
        let target_edge = self.tree.nodes[target].edges_out.get(&edge.name);

        // A peer edge on the target, when the target is not a top node, blocks
        // placement: a peer cannot go inside the node that peers on it.
        // Required or optional, both kinds block: an optional peer is still a
        // peer, and placing one inside its own dependent would hide the
        // dependent's own version from Node's upward walk.
        if let Some(te) = target_edge
            && te.kind.is_peer()
            && !self.tree.nodes[target].is_top()
        {
            return Placement::Conflict;
        }

        // With nothing there, the target's own edge on this name must be
        // satisfiable -- unless this IS that edge, in which case it is the one
        // being placed and there is nothing to contradict.
        if current.is_none()
            && let Some(te) = target_edge
            && !(te.from == edge.from && te.name == edge.name)
            && !dep_matches_edge(dep, te)
        {
            return Placement::Conflict;
        }

        match current {
            Some(current) => self.can_place_current(target, current, edge, dep, explicit),
            None => self.can_place_empty(target, edge, dep),
        }
    }

    /// There is already a node of this name under `target`.
    fn can_place_current(
        &self,
        target: usize,
        current: usize,
        edge: &Edge,
        dep: &Node,
        explicit: bool,
    ) -> Placement {
        // Read what is needed up front: `can_replace` and the nesting-target
        // walk below both borrow the tree, and holding a `&Node` across them
        // would borrow it twice.
        let (current_version, same, current_satisfies) = {
            let current_node = &self.tree.nodes[current];
            (
                current_node.version.clone(),
                matches(current_node, dep),
                edge.satisfied_by(current_node),
            )
        };

        // npm's first branch: the SAME package (by integrity, then `resolved`,
        // then name and version) that also satisfies this edge. Keep it, or
        // replace it when the request was explicit -- `explicitRequest` means
        // "the user asked for this name", which is what `oam add` sets.
        //
        // The `satisfies` guard is load-bearing and easy to drop: a matching
        // package can still fail this edge, and npm then falls through to the
        // checks below rather than keeping it.
        if same && current_satisfies {
            return if explicit {
                Placement::Replace
            } else {
                Placement::Keep
            };
        }

        // A newer (or equal) candidate that can replace the current one.
        let try_replace = dep.version.compare(&current_version) != std::cmp::Ordering::Less;
        if try_replace && self.can_replace(current, dep) {
            return Placement::Replace;
        }

        // The current one satisfies the edge and the request was not explicit:
        // leave it.
        if current_satisfies && !explicit {
            return Placement::Keep;
        }

        // This is the deepest place the dep could go, and something else is
        // there: if the target is the node that depends on it, it has to be
        // replaced here rather than nested further.
        let my_deepest = self.deepest_nesting_target(edge.from, &edge.name);
        if target != my_deepest {
            return Placement::Conflict;
        }
        if !edge.kind.is_peer() && target == edge.from {
            return Placement::Replace;
        }
        Placement::Conflict
    }

    /// Nothing of this name is directly under `target`.
    fn can_place_empty(&self, target: usize, edge: &Edge, dep: &Node) -> Placement {
        // A node reachable from `target` by walking up, which a descendant of
        // `target` may be relying on: if `dep` cannot satisfy that dependent's
        // edge, putting it here would shadow the one they resolve to.
        if let Some(reachable) = self.tree.resolve_name(target, &edge.name) {
            for (from, their_edge) in self.edges_into(reachable) {
                if self.is_descendant_of(from, target) && !their_edge.satisfied_by(dep) {
                    return Placement::Conflict;
                }
            }
        }
        Placement::Ok
    }

    /// Whether `node` is `ancestor` or below it.
    fn is_descendant_of(&self, node: usize, ancestor: usize) -> bool {
        let mut current = Some(node);
        while let Some(index) = current {
            if index == ancestor {
                return true;
            }
            current = self.tree.nodes[index].parent;
        }
        false
    }

    /// Places the node that satisfies `edge`, returning its index.
    ///
    /// npm's `PlaceDep`: walk up from the deepest possible target toward the
    /// root, keeping the last target where the node can go without conflict
    /// and stopping at the first `Conflict` -- so the node lands at the
    /// shallowest legal slot. A node that can go nowhere is an error -- this
    /// resolver has no `--force` and no peer-conflict override, so a conflict
    /// is reported rather than papered over.
    ///
    /// Returns the node the edge now points at, and whether the tree's shape
    /// changed: an `Ok` or `Replace` inserts or detaches a node (`true`), a
    /// `Keep` only points the edge at a node already in place (`false`).
    fn place(&mut self, edge: &Edge) -> Result<(Option<usize>, bool), ResolveError> {
        // npm's `explicitRequest`: the user asked for this name by name. It
        // only applies to the edge the user actually expressed, which is a
        // root edge -- an explicit name must never force a transitive edge to
        // replace a satisfying version deeper in the tree.
        let explicit = self.tree.nodes[edge.from].is_root && self.explicit.contains(&edge.name);

        // An optional peer NEVER places a node of its own -- it is a
        // constraint on what is already in the tree, not a request to fetch
        // anything. npm's `#problemEdges` skips a missing `peerOptional`
        // edge unless it was explicitly requested, and `#loadPeerSet` leaves
        // one alone when the tree has no provider for the name at all or
        // already has a satisfying one.
        //
        // Placing the peer merely because the registry could satisfy it pulls
        // every optional-peer subtree into the lockfile (a `vite` /
        // `vitest` / `tsup` project drags in `jsdom`, `sass`, `@swc/core` and
        // their platform packages). And a node placed by an optional-peer
        // edge stays `extraneous` in the flag pass (`calc-dep-flags`'s
        // `!(peer && optional)` rule) -- which suppresses `optional: true` on
        // its own platform dependencies, so the installer refuses a *required*
        // package built for another platform, and the lockfile names an entry
        // the installer skips. Only linking to a provider already in scope
        // avoids both.
        //
        // `explicit` is npm's `explicitRequest` (a root edge the user named).
        // A root optional peer comes from `peerDependenciesMeta` read by
        // `from_manifest` / `load_root_edges`, and is fetched only when the
        // caller names it: `oam add` passes the names it was given, while
        // `oam install` and `oam update` pass none.
        if edge.kind == EdgeKind::PeerOptional {
            if let Some(index) = self.tree.resolve_name(edge.from, &edge.name) {
                if edge.satisfied_by(&self.tree.nodes[index]) {
                    // The provider already in scope satisfies the peer: link
                    // it, with no registry round trip (npm keeps it too).
                    self.set_edge_target(edge, index);
                    return Ok((Some(index), false));
                }
                // Present but incompatible provider: give up rather than
                // displace a required dependency or nest a copy. npm 11
                // reports `ERESOLVE` here; oam is deliberately lenient.
                self.give_up_on_optional_peer(edge);
                return Ok((None, false));
            }
            if !explicit {
                self.give_up_on_optional_peer(edge);
                return Ok((None, false));
            }
        }

        // An optional peer whose range nothing on the registry satisfies is
        // skipped, not fatal: npm treats an optional peer as a constraint the
        // tree may leave unsatisfied, which is the whole point of
        // `peerDependenciesMeta`. Only `NoMatch` is swallowed -- a registry
        // that could not be reached (`Source`) or a spec that cannot be read
        // (`UnsupportedSpec`) is still reported, because that is an
        // infrastructure or project problem, not an unsatisfiable constraint,
        // and hiding it would write a lockfile missing a peer the user
        // believes is installed. Only an explicitly requested optional peer
        // reaches here: a transitive or unnamed one was already resolved or
        // given up on by the guard above.
        let dep = match self.node_for_edge(edge) {
            Ok(dep) => dep,
            Err(ResolveError::NoMatch { .. }) if edge.kind == EdgeKind::PeerOptional => {
                self.give_up_on_optional_peer(edge);
                return Ok((None, false));
            }
            Err(e) => return Err(e),
        };
        let start = self.deepest_nesting_target(edge.from, &edge.name);

        let mut chosen: Option<(usize, Placement)> = None;
        for target in self.ancestry(start) {
            let placement = self.can_place(target, edge, &dep, explicit);
            if placement == Placement::Conflict {
                break;
            }
            chosen = Some((target, placement));
        }

        let Some((target, placement)) = chosen else {
            // Defensive for an explicitly requested optional peer: every
            // target it could go to conflicted, so it is left out rather than
            // displacing what is there -- the same give-up the unplaceable
            // arms above perform. The edge stays unresolved, and `given_up`
            // stops the fixpoint re-offering it.
            if edge.kind == EdgeKind::PeerOptional {
                self.give_up_on_optional_peer(edge);
                return Ok((None, false));
            }
            // Nothing could be placed. For a required peer edge this is npm's
            // ERESOLVE; for a registry dependency it means the tree cannot
            // express the request, which is a real failure and not something
            // to warn about. Either way the message names the package and the
            // spec the requester asked for.
            return Err(ResolveError::NoMatch {
                name: edge.name.clone(),
                spec: edge.spec.clone(),
            });
        };

        if placement == Placement::Keep {
            // Something satisfying is already in place: point the edge at it.
            // `can_place` returns `Keep` only when a satisfying node exists in
            // scope, so the lookup succeeds; if it ever does not, that is a
            // conflict rather than something to paper over.
            let index = self.tree.resolve_name(target, &edge.name);
            match index {
                Some(index) => {
                    self.set_edge_target(edge, index);
                    return Ok((Some(index), false));
                }
                None => {
                    return Err(ResolveError::NoMatch {
                        name: edge.name.clone(),
                        spec: edge.spec.clone(),
                    });
                }
            }
        }

        // Whatever is there now, capture it BEFORE inserting: `insert_node`
        // overwrites the parent's child slot, so the old index is no longer
        // reachable afterwards.
        let old = self.tree.nodes[target].children.get(&edge.name).copied();
        let index = self.insert_node(target, dep);
        if placement == Placement::Replace
            && let Some(old) = old
            && old != index
        {
            self.detach_subtree(old);
        }
        self.set_edge_target(edge, index);
        Ok((Some(index), true))
    }

    /// The node that satisfies `edge`: a pinned lockfile version, else a
    /// freshly picked one.
    fn node_for_edge(&mut self, edge: &Edge) -> Result<Node, ResolveError> {
        // A version the caller already pinned and that still satisfies is
        // reused, so an update does not churn versions it did not have to.
        //
        // Except for an explicit request: the user named this dependency, so
        // it gets a fresh pick from the registry (npm's `explicitRequest`
        // fetches the spec rather than reusing the lockfile node). Reusing the
        // pin here would make `oam add foo` silently keep the old version --
        // `can_place`'s REPLACE would then swap the pin for itself. The same
        // root-only scope as `place` applies, so a transitive edge on the
        // same name still keeps its pin.
        //
        // The pin check runs BEFORE any packument fetch. A pin rebuilt from
        // its lockfile entry carries the manifest ([`Pin::manifest`]), so a
        // satisfying one answers the edge with no request at all; only a bare
        // pin (or no satisfying pin) asks the source, because the manifest of
        // a bare pin is the packument's `versions[version]`.
        let explicit = self.tree.nodes[edge.from].is_root && self.explicit.contains(&edge.name);
        let mut bare: Vec<&str> = Vec::new();
        if !explicit && let Some(range) = &edge.range {
            // The newest satisfying pin wins, by semver precedence rather
            // than by text: `"1.30.0"` sorts before `"1.3.0"` as text but is
            // the higher version. The raw pin text is kept for the manifest
            // lookup, because that is the key the packument spells.
            let mut pins: Vec<&Pin> = self
                .existing
                .iter()
                .filter(|pin| pin.name == edge.name)
                .filter(|pin| Version::parse_loose(&pin.version).is_ok())
                .collect();
            pins.sort_by(|a, b| {
                let va = Version::parse_loose(&a.version).expect("filtered on parse");
                let vb = Version::parse_loose(&b.version).expect("filtered on parse");
                vb.compare(&va).then_with(|| a.version.cmp(&b.version))
            });
            for pin in pins {
                let parsed = Version::parse_loose(&pin.version).expect("filtered on parse");
                if !range.satisfied_by(&parsed) {
                    continue;
                }
                if let Some(manifest) = &pin.manifest {
                    return Ok(node_from_manifest(&edge.name, &pin.version, manifest));
                }
                bare.push(&pin.version);
            }
        }

        let packument = self.source.packument(&edge.name)?;
        for version in bare {
            if let Some(manifest) = packument
                .get("versions")
                .and_then(Value::as_object)
                .and_then(|versions| versions.get(version))
            {
                return Ok(node_from_manifest(&edge.name, version, manifest));
            }
        }

        let picked =
            pick(&edge.name, &packument, &edge.spec, None, &self.env).map_err(|e| match e {
                PickError::NoMatch { .. } | PickError::UnknownTag { .. } => ResolveError::NoMatch {
                    name: edge.name.clone(),
                    spec: edge.spec.clone(),
                },
                other => ResolveError::Source {
                    name: edge.name.clone(),
                    reason: other.to_string(),
                },
            })?;
        Ok(node_from_manifest(
            &edge.name,
            &picked.version,
            &picked.manifest,
        ))
    }

    /// Adds `dep` as a child of `target`, with its own edges loaded.
    fn insert_node(&mut self, target: usize, dep: Node) -> usize {
        let index = self.tree.nodes.len();
        let mut node = dep;
        node.parent = Some(target);
        let name = node.name.clone();
        self.tree.nodes.push(node);
        self.tree.nodes[target].children.insert(name, index);
        self.load_edges(index);
        index
    }

    /// Loads `node`'s outgoing edges from its manifest.
    ///
    /// Only the maps npm loads for the node's position: `devDependencies` for
    /// a top node (which, with no workspaces and no links, means the root --
    /// a placed package is never top), and `peer`/`prod`/`optional` for
    /// everything.
    fn load_edges(&mut self, node: usize) {
        let is_top = self.tree.nodes[node].is_top();
        let manifest = self.tree.nodes[node].manifest.clone();
        let mut edges: BTreeMap<String, Edge> = BTreeMap::new();
        // `peerDependenciesMeta` decides which peers are optional. A peer is
        // OPTIONAL only when the meta entry is an object with
        // `optional: true`; anything else (absent, an object without the key,
        // `{optional: false}`, a non-object) leaves it required, which is
        // npm's own reading and what `entry::optional_peer` encodes.
        let peer_meta = manifest.get("peerDependenciesMeta");
        // Peer first, then prod and optional: npm's load order, where the last
        // kind loaded for a name wins. So a name in both `peerDependencies`
        // and `dependencies` ends up a prod edge, as npm's `#loadDeps` does.
        if let Some(deps) = manifest.get("peerDependencies").and_then(Value::as_object) {
            for (name, spec) in deps {
                let spec = spec.as_str().unwrap_or_default();
                let kind = if crate::entry::optional_peer(peer_meta, name) {
                    EdgeKind::PeerOptional
                } else {
                    EdgeKind::Peer
                };
                match make_edge(node, name, spec, kind) {
                    Ok(edge) => {
                        edges.insert(name.clone(), edge);
                    }
                    Err(e) => self.skip_edge(node, name, spec, e),
                }
            }
        }
        let groups: [(&str, EdgeKind); 2] = [
            ("dependencies", EdgeKind::Prod),
            ("optionalDependencies", EdgeKind::Optional),
        ];
        for (field, kind) in groups {
            let Some(deps) = manifest.get(field).and_then(Value::as_object) else {
                continue;
            };
            for (name, spec) in deps {
                let spec = spec.as_str().unwrap_or_default();
                // A spec this resolver cannot model is skipped rather than
                // refused here: a transitive dependency of a package the user
                // asked for is not something they can act on, and npm installs
                // such a package's other dependencies anyway. The skip is
                // recorded in `Tree::skipped` and callers surface it as a
                // warning.
                match make_edge(node, name, spec, kind) {
                    Ok(edge) => {
                        edges.insert(name.clone(), edge);
                    }
                    Err(e) => self.skip_edge(node, name, spec, e),
                }
            }
        }
        if is_top && let Some(deps) = manifest.get("devDependencies").and_then(Value::as_object) {
            for (name, spec) in deps {
                let spec = spec.as_str().unwrap_or_default();
                match make_edge(node, name, spec, EdgeKind::Dev) {
                    Ok(edge) => {
                        edges.insert(name.clone(), edge);
                    }
                    Err(e) => self.skip_edge(node, name, spec, e),
                }
            }
        }
        for edge in edges.values() {
            self.tree.nodes[node]
                .edges_out
                .insert(edge.name.clone(), edge.clone());
        }
    }

    /// Records a transitive spec `make_edge` refused in `skipped`, so it is
    /// surfaced to the caller as a warning rather than dropped silently.
    fn skip_edge(&mut self, node: usize, name: &str, spec: &str, error: ResolveError) {
        let requester = self.tree.nodes[node].name.clone();
        self.skipped.push(Skipped {
            requester,
            name: name.to_owned(),
            spec: spec.to_owned(),
            reason: error.to_string(),
        });
    }

    /// Points every edge with this name and source at `to`.
    fn set_edge_target(&mut self, edge: &Edge, to: usize) {
        let from = edge.from;
        if let Some(slot) = self.tree.nodes[from].edges_out.get_mut(&edge.name) {
            slot.to = Some(to);
        }
        // A node's own `dev`/`optional` marking follows the edge that placed
        // it, so the entry writer can record the right flags.
        if self.tree.nodes[to].parent.is_some() && !self.tree.nodes[to].is_root {
            if edge.kind == EdgeKind::Dev {
                self.tree.nodes[to].dev = true;
            }
            if edge.kind == EdgeKind::Optional {
                self.tree.nodes[to].optional = true;
            }
        }
    }

    /// Detaches a node and its whole subtree, and un-points every edge that
    /// resolved to anything in it.
    ///
    /// Liveness is decided by reachability from the root ([`Tree::live`]), so
    /// this does not have to walk the subtree: it clears the node's own parent
    /// link, and everything under it stops being reachable in the same step.
    /// The edges pointing into the detached set are reset to `None` so they
    /// become problem edges again and get re-resolved, rather than keeping a
    /// target that is no longer in the tree.
    fn detach_subtree(&mut self, node: usize) {
        // Collect the detached set first, so the edge sweep below is one pass.
        let mut detached: BTreeSet<usize> = BTreeSet::new();
        let mut stack = vec![node];
        while let Some(index) = stack.pop() {
            if !detached.insert(index) {
                continue;
            }
            for child in self.tree.nodes[index].children.values() {
                stack.push(*child);
            }
        }
        if let Some(parent) = self.tree.nodes[node].parent {
            let name = self.tree.nodes[node].name.clone();
            if self.tree.nodes[parent].children.get(&name) == Some(&node) {
                self.tree.nodes[parent].children.remove(&name);
            }
        }
        self.tree.nodes[node].parent = None;
        // Any edge that pointed into the detached set is unresolved again.
        for index in 0..self.tree.nodes.len() {
            for edge in self.tree.nodes[index].edges_out.values_mut() {
                if edge.to.is_some_and(|to| detached.contains(&to)) {
                    edge.to = None;
                }
            }
        }
    }
}

/// Whether `dep` satisfies `edge`, for the target-edge check.
fn dep_matches_edge(dep: &Node, edge: &Edge) -> bool {
    edge.satisfied_by(dep)
}

/// Classifies a spec and builds an edge, refusing what cannot be resolved.
///
/// A free function rather than a method: [`Resolver::load_edges`] holds a
/// `&mut self` while building the edges, and a `&self` method call there would
/// be a second borrow.
fn make_edge(from: usize, name: &str, spec: &str, kind: EdgeKind) -> Result<Edge, ResolveError> {
    let parsed = Spec::resolve(name, spec, crate::spec::Platform::HOST).map_err(|e| {
        ResolveError::UnsupportedSpec {
            name: name.to_owned(),
            spec: spec.to_owned(),
            reason: e.to_string(),
        }
    })?;
    let range = match parsed.kind() {
        SpecKind::Version(version) => {
            // An exact version is a range of one, so `satisfied_by` works the
            // same way for both.
            Some(
                Range::parse_with(&version.normalized(), Options::LOOSE).map_err(|_| {
                    ResolveError::UnsupportedSpec {
                        name: name.to_owned(),
                        spec: spec.to_owned(),
                        reason: "the version is not a range".to_owned(),
                    }
                })?,
            )
        }
        SpecKind::Range(range) => Some(range.clone()),
        // A tag resolves to whatever the registry's tag points at; there is
        // nothing to compare a range against, so the picked version is taken
        // as satisfying.
        SpecKind::Tag(_) => None,
        other => {
            return Err(ResolveError::UnsupportedSpec {
                name: name.to_owned(),
                spec: spec.to_owned(),
                reason: format!(
                    "{} dependencies are not supported yet (registry versions, ranges and tags \
                     only)",
                    other.name()
                ),
            });
        }
    };
    Ok(Edge {
        name: name.to_owned(),
        spec: spec.to_owned(),
        range,
        kind,
        to: None,
        from,
    })
}

/// npm's `matches`: the same package, decided by integrity, then `resolved`,
/// then name and version.
fn matches(current: &Node, dep: &Node) -> bool {
    if current.name != dep.name {
        return false;
    }
    if let (Some(a), Some(b)) = (&current.integrity, &dep.integrity) {
        return a == b;
    }
    if let (Some(a), Some(b)) = (&current.resolved, &dep.resolved) {
        return a == b;
    }
    package_name(&current.manifest) == package_name(&dep.manifest) && current.version == dep.version
}

/// The manifest's own `name`, which differs from the installed name for an
/// alias (`"x": "npm:other@1"`).
fn package_name(manifest: &Value) -> Option<String> {
    manifest
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// A node built from a packument's version object.
fn node_from_manifest(name: &str, version: &str, manifest: &Value) -> Node {
    let parsed = Version::parse_loose(version).unwrap_or_else(|_| {
        // A version the packument lists but that is not semver cannot be
        // compared; `pick` never returns one, so this is unreachable for a
        // picked version and only guards a pinned one.
        Version::parse("0.0.0").expect("valid")
    });
    Node {
        name: name.to_owned(),
        version: parsed,
        manifest: manifest.clone(),
        resolved: manifest
            .get("dist")
            .and_then(|d| d.get("tarball"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        integrity: manifest
            .get("dist")
            .and_then(|d| d.get("integrity"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        parent: None,
        children: BTreeMap::new(),
        edges_out: BTreeMap::new(),
        is_root: false,
        dev: false,
        optional: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A version without peers, for [`source`]: `(version, dependencies)`.
    type PlainVersion<'a> = (&'a str, &'a [(&'a str, &'a str)]);

    /// A source with the given packages, each a list of
    /// `(version, dependencies)`.
    fn source(packages: &[(&str, &[PlainVersion<'_>])]) -> MapSource {
        let mut source = MapSource::new();
        for (name, versions) in packages {
            source.publish(name, versions);
        }
        source
    }

    fn root(deps: &[(&str, &str)]) -> RootManifest {
        RootManifest {
            name: Some("root".to_owned()),
            version: Some("1.0.0".to_owned()),
            dependencies: deps
                .iter()
                .map(|(n, s)| ((*n).to_owned(), (*s).to_owned()))
                .collect(),
            ..Default::default()
        }
    }

    /// A root whose `peerDependencies` are `(name, range, optional)`.
    fn root_with_peers(peers: &[(&str, &str, bool)]) -> RootManifest {
        let mut manifest = RootManifest {
            name: Some("root".to_owned()),
            version: Some("1.0.0".to_owned()),
            ..Default::default()
        };
        for (name, range, optional) in peers {
            manifest
                .peer_dependencies
                .push(((*name).to_owned(), (*range).to_owned()));
            if *optional {
                manifest.optional_peers.insert((*name).to_owned());
            }
        }
        manifest
    }

    /// The keys of a resolved tree, sorted for a stable assertion.
    fn keys(tree: &Tree) -> Vec<String> {
        let mut keys = tree.keys();
        keys.sort();
        keys
    }

    /// A single dependency with no transitive deps lands at the top level.
    #[test]
    fn a_simple_dependency_is_hoisted_to_the_top() {
        let mut src = source(&[("ms", &[("2.1.3", &[])])]);
        let tree = resolve(
            &root(&[("ms", "^2.1.3")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(keys(&tree), ["", "node_modules/ms"]);
        assert_eq!(tree.nodes[1].version.normalized(), "2.1.3");
    }

    /// A shared transitive dependency is hoisted to the top level, not
    /// duplicated under each dependent -- this is what makes the tree a
    /// *hoisted* one rather than a nested one.
    #[test]
    fn a_shared_dependency_is_hoisted_not_duplicated() {
        let mut src = source(&[
            ("a", &[("1.0.0", &[("c", "^1.0.0")])]),
            ("b", &[("1.0.0", &[("c", "^1.0.0")])]),
            ("c", &[("1.0.0", &[])]),
        ]);
        let tree = resolve(
            &root(&[("a", "^1.0.0"), ("b", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .unwrap();
        // One c at the top, not two nested copies.
        assert_eq!(
            keys(&tree),
            ["", "node_modules/a", "node_modules/b", "node_modules/c"]
        );
    }

    /// The documented non-deduping case: npm favours a higher version at a
    /// higher level over maximum dedup, so
    ///
    /// ```text
    /// root -> (a@1, b@2)
    /// a    -> (b@1)
    /// ```
    ///
    /// produces `a@1 -> b@1` nested under a, plus a top-level `b@2`.
    #[test]
    fn a_conflicting_transitive_dependency_is_nested() {
        let mut src = source(&[
            ("a", &[("1.0.0", &[("b", "^1.0.0")])]),
            ("b", &[("1.0.0", &[]), ("2.0.0", &[])]),
        ]);
        let tree = resolve(
            &root(&[("a", "^1.0.0"), ("b", "^2.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .unwrap();

        // b@2 at the top (the root asked for ^2), and b@1 nested under a.
        let top_b = tree.at_key("node_modules/b").expect("a top-level b");
        assert_eq!(tree.nodes[top_b].version.normalized(), "2.0.0");
        let nested_b = tree
            .at_key("node_modules/a/node_modules/b")
            .expect("b@1 nested under a, where a can still reach it");
        assert_eq!(tree.nodes[nested_b].version.normalized(), "1.0.0");

        // a must resolve b to the nested copy, not the top-level one. This is
        // the invariant nesting exists to keep, and the reason a placement bug
        // is a silent runtime bug rather than an install error.
        let a_index = tree.at_key("node_modules/a").expect("a");
        let a_b = tree.resolve_name(a_index, "b").expect("a resolves b");
        assert_eq!(tree.nodes[a_b].version.normalized(), "1.0.0");
    }

    /// Each dependent resolves its own conflicting transitive dependency to a
    /// version that satisfies its own range -- never to the other's.
    #[test]
    fn each_dependent_resolves_a_satisfying_version() {
        let mut src = source(&[
            ("a", &[("1.0.0", &[("c", "^1.0.0")])]),
            ("c", &[("1.0.0", &[]), ("2.0.0", &[])]),
            ("d", &[("1.0.0", &[("c", "^2.0.0")])]),
        ]);
        let tree = resolve(
            &root(&[("a", "^1.0.0"), ("d", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .unwrap();

        let a_index = tree.at_key("node_modules/a").expect("a");
        let d_index = tree.at_key("node_modules/d").expect("d");
        let a_c = tree.resolve_name(a_index, "c").expect("a resolves c");
        assert_eq!(
            tree.nodes[a_c].version.normalized(),
            "1.0.0",
            "a resolves c@1"
        );
        let d_c = tree.resolve_name(d_index, "c").expect("d resolves c");
        assert_eq!(
            tree.nodes[d_c].version.normalized(),
            "2.0.0",
            "d resolves c@2"
        );
        assert_ne!(a_c, d_c, "the two copies are different nodes");
    }

    /// An existing pin that still satisfies the range is reused, so an update
    /// does not churn a version it did not have to.
    #[test]
    fn a_satisfying_pin_is_reused() {
        let mut src = source(&[("ms", &[("2.1.0", &[]), ("2.1.3", &[]), ("2.2.0", &[])])]);
        // The lockfile pinned 2.1.0, which still satisfies ^2.1.0.
        let tree = resolve(
            &root(&[("ms", "^2.1.0")]),
            &mut src,
            &EngineEnv::none(),
            &[Pin::new("ms", "2.1.0")],
            &[],
        )
        .unwrap();
        assert_eq!(
            tree.nodes[1].version.normalized(),
            "2.1.0",
            "the pin is reused rather than upgraded"
        );
    }

    /// A pin that no longer satisfies is ignored, and the best match is picked.
    #[test]
    fn a_pin_outside_the_range_is_not_reused() {
        let mut src = source(&[("ms", &[("1.0.0", &[]), ("2.1.3", &[])])]);
        let tree = resolve(
            &root(&[("ms", "^2.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[Pin::new("ms", "1.0.0")],
            &[],
        )
        .unwrap();
        assert_eq!(tree.nodes[1].version.normalized(), "2.1.3");
    }

    /// A transitive dependency whose spec the resolver cannot model (a git
    /// URL here) does not fail the resolve: it is skipped and recorded in
    /// `Tree::skipped`, so a caller can warn about it instead of losing it.
    #[test]
    fn a_transitive_unmodellable_spec_is_recorded_as_skipped() {
        let git_spec = "git+https://example.test/x.git";
        let mut src = source(&[("a", &[("1.0.0", &[("x", git_spec)])])]);
        let tree = resolve(
            &root(&[("a", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .expect("a skipped transitive spec does not fail the resolve");
        assert_eq!(keys(&tree), ["", "node_modules/a"]);
        assert_eq!(tree.skipped.len(), 1, "{:?}", tree.skipped);
        let skipped = &tree.skipped[0];
        assert_eq!(skipped.requester, "a");
        assert_eq!(skipped.name, "x");
        assert_eq!(skipped.spec, git_spec);
        assert!(
            skipped.reason.contains("git"),
            "the reason names the kind: {}",
            skipped.reason
        );
    }

    /// Among several satisfying pins, the highest semver version is reused --
    /// not the first in text order: `"1.30.0"` sorts before `"1.3.0"` as text
    /// but is the newer version.
    #[test]
    fn the_highest_satisfying_pin_is_reused_by_semver_order() {
        let mut src = source(&[("ms", &[("1.3.0", &[]), ("1.30.0", &[])])]);
        let tree = resolve(
            &root(&[("ms", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[Pin::new("ms", "1.3.0"), Pin::new("ms", "1.30.0")],
            &[],
        )
        .unwrap();
        assert_eq!(
            tree.nodes[1].version.normalized(),
            "1.30.0",
            "the higher semver pin is reused"
        );
    }

    /// A pin carrying the manifest rebuilt from its lockfile entry satisfies
    /// the edge WITHOUT a packument request: the source never even holds the
    /// package, so a fetch would fail the resolve.
    #[test]
    fn a_manifest_pin_is_reused_without_a_packument_fetch() {
        let mut inner = MapSource::new();
        inner.publish("ms", &[("2.1.3", &[])]);
        let mut src = RecordingSource::new(inner);
        let pin = Pin::with_manifest(
            "ms",
            "2.1.0",
            json!({
                "name": "ms",
                "version": "2.1.0",
                "dist": {
                    "tarball": "https://registry.example.test/ms/-/ms-2.1.0.tgz",
                    "integrity": "sha512-ms210"
                }
            }),
        );
        let tree = resolve(
            &root(&[("ms", "^2.1.0")]),
            &mut src,
            &EngineEnv::none(),
            &[pin],
            &[],
        )
        .unwrap();
        let index = tree
            .at_key("node_modules/ms")
            .expect("ms placed from its pin");
        assert_eq!(tree.nodes[index].version.normalized(), "2.1.0");
        assert_eq!(
            tree.nodes[index].resolved.as_deref(),
            Some("https://registry.example.test/ms/-/ms-2.1.0.tgz"),
            "dist.tarball comes from the rebuilt manifest"
        );
        assert_eq!(tree.nodes[index].integrity.as_deref(), Some("sha512-ms210"));
        assert!(
            src.requests.is_empty(),
            "the pinned package was never fetched: {:?}",
            src.requests
        );
    }

    /// A reused manifest pin's own dependencies are loaded from the manifest
    /// and resolved normally (the pin only short-circuits the pinned package's
    /// packument).
    #[test]
    fn a_manifest_pin_loads_its_edges_and_resolves_them() {
        let mut src = source(&[("c", &[("1.0.0", &[])])]);
        let pin = Pin::with_manifest(
            "a",
            "1.0.0",
            json!({
                "name": "a",
                "version": "1.0.0",
                "dependencies": { "c": "^1.0.0" },
                "dist": {
                    "tarball": "https://registry.example.test/a/-/a-1.0.0.tgz",
                    "integrity": "sha512-a100"
                }
            }),
        );
        let tree = resolve(
            &root(&[("a", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[pin],
            &[],
        )
        .unwrap();
        assert_eq!(
            keys(&tree),
            ["", "node_modules/a", "node_modules/c"],
            "the pin's dependency edge placed c"
        );
        assert_eq!(
            tree.nodes[tree.at_key("node_modules/c").unwrap()]
                .version
                .normalized(),
            "1.0.0"
        );
    }

    /// An explicit request ignores a manifest pin (the user named the
    /// package, so it gets a fresh pick and the registry IS asked).
    #[test]
    fn an_explicit_request_ignores_a_manifest_pin() {
        let mut src = RecordingSource::new(source(&[("ms", &[("2.1.0", &[]), ("2.1.3", &[])])]));
        let pin = Pin::with_manifest(
            "ms",
            "2.1.0",
            json!({
                "name": "ms",
                "version": "2.1.0",
                "dist": {
                    "tarball": "https://registry.example.test/ms/-/ms-2.1.0.tgz",
                    "integrity": "sha512-ms210"
                }
            }),
        );
        let tree = resolve(
            &root(&[("ms", "^2.1.0")]),
            &mut src,
            &EngineEnv::none(),
            &[pin],
            &["ms".to_owned()],
        )
        .unwrap();
        let index = tree.at_key("node_modules/ms").expect("ms placed");
        assert_eq!(tree.nodes[index].version.normalized(), "2.1.3");
        assert_eq!(src.requests, ["ms"], "the explicit request fetched");
    }

    /// A manifest pin that no longer satisfies the range is ignored and the
    /// registry picks the best match, exactly as a bare pin behaves.
    #[test]
    fn a_manifest_pin_outside_the_range_is_not_reused() {
        let mut src = RecordingSource::new(source(&[("ms", &[("1.0.0", &[]), ("2.1.3", &[])])]));
        let pin = Pin::with_manifest(
            "ms",
            "1.0.0",
            json!({
                "name": "ms",
                "version": "1.0.0",
                "dist": {
                    "tarball": "https://registry.example.test/ms/-/ms-1.0.0.tgz",
                    "integrity": "sha512-ms100"
                }
            }),
        );
        let tree = resolve(
            &root(&[("ms", "^2.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[pin],
            &[],
        )
        .unwrap();
        assert_eq!(tree.nodes[1].version.normalized(), "2.1.3");
        assert_eq!(src.requests, ["ms"], "the registry answered the pick");
    }

    /// A transitive dependency is resolved with its `dist`, so the entry
    /// writer has a tarball and an integrity to record.
    #[test]
    fn a_transitive_dependency_is_resolved_with_its_dist() {
        let mut src = source(&[
            ("a", &[("1.0.0", &[("c", "^1.0.0")])]),
            ("c", &[("1.0.0", &[])]),
        ]);
        let tree = resolve(
            &root(&[("a", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .unwrap();
        let c = tree.at_key("node_modules/c").expect("c is resolved");
        assert!(
            tree.nodes[c].resolved.is_some(),
            "the resolved tarball is recorded"
        );
        assert!(
            tree.nodes[c].integrity.is_some(),
            "the integrity is recorded"
        );
    }

    /// A spec that is not a registry range is refused by name: it is the
    /// user's own dependency, and they can act on it.
    #[test]
    fn a_non_registry_root_spec_is_refused_by_name() {
        let mut src = source(&[("a", &[("1.0.0", &[])])]);
        let mut manifest = root(&[]);
        manifest.dependencies = vec![("a".to_owned(), "git+https://example.test/a.git".to_owned())];
        match resolve(&manifest, &mut src, &EngineEnv::none(), &[], &[]) {
            Err(ResolveError::UnsupportedSpec { name, reason, .. }) => {
                assert_eq!(name, "a");
                assert!(reason.contains("git"), "names the kind: {reason}");
            }
            other => panic!("expected an UnsupportedSpec refusal, got {other:?}"),
        }
    }

    /// Workspaces are refused before anything is placed.
    #[test]
    fn workspaces_are_refused_by_name() {
        let manifest = json!({
            "name": "root",
            "version": "1.0.0",
            "workspaces": ["packages/*"]
        });
        match RootManifest::from_manifest(&manifest) {
            Err(ResolveError::Unsupported { what }) => {
                assert!(what.contains("workspace"), "{what}");
            }
            other => panic!("expected a workspace refusal, got {other:?}"),
        }
    }

    /// Nothing satisfies the range: a named failure, not a panic and not an
    /// empty tree.
    #[test]
    fn an_unsatisfiable_range_is_a_named_failure() {
        let mut src = source(&[("ms", &[("1.0.0", &[])])]);
        match resolve(
            &root(&[("ms", "^2.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        ) {
            Err(ResolveError::NoMatch { name, spec }) => {
                assert_eq!(name, "ms");
                assert_eq!(spec, "^2.0.0");
            }
            other => panic!("expected NoMatch, got {other:?}"),
        }
    }

    /// A missing package is reported by name.
    #[test]
    fn a_missing_package_is_reported_by_name() {
        let mut src = source(&[]);
        match resolve(
            &root(&[("nope", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        ) {
            Err(ResolveError::Source { name, .. }) => assert_eq!(name, "nope"),
            other => panic!("expected a Source error, got {other:?}"),
        }
    }

    /// The tree's keys are the lockfile keys: root first, a parent before its
    /// nested child.
    #[test]
    fn the_keys_are_lockfile_keys() {
        let mut src = source(&[
            ("a", &[("1.0.0", &[("b", "^1.0.0")])]),
            ("b", &[("1.0.0", &[]), ("2.0.0", &[])]),
        ]);
        let tree = resolve(
            &root(&[("a", "^1.0.0"), ("b", "^2.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .unwrap();
        let keys = tree.keys();
        assert_eq!(keys[0], "", "the root key comes first");
        for key in &keys[1..] {
            assert!(
                key.starts_with("node_modules/"),
                "{key} is a node_modules path"
            );
        }
        let a = keys.iter().position(|k| k == "node_modules/a").expect("a");
        let nested = keys
            .iter()
            .position(|k| k == "node_modules/a/node_modules/b")
            .expect("the nested b");
        assert!(a < nested, "a parent precedes its nested child");
    }

    /// `live_keys` pairs each key with the index of the node that holds it,
    /// in the same depth-then-key order `keys()` returns, and every index is
    /// live -- the writer iterates this pairing rather than looking keys up
    /// one by one.
    #[test]
    fn live_keys_pairs_each_key_with_its_live_node() {
        let mut src = source(&[
            ("a", &[("1.0.0", &[("b", "^1.0.0")])]),
            ("b", &[("1.0.0", &[]), ("2.0.0", &[])]),
        ]);
        let tree = resolve(
            &root(&[("a", "^1.0.0"), ("b", "^2.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .unwrap();
        let live = tree.live();
        let pairs = tree.live_keys();
        assert_eq!(
            pairs.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(),
            tree.keys(),
            "same order as keys()"
        );
        for (key, index) in &pairs {
            assert!(live.contains(index), "{key} points at a live node");
            assert_eq!(
                &tree.nodes[*index].key(&tree.nodes),
                key,
                "the index is the node that holds the key"
            );
        }
    }

    /// `can_replace` skips an edge from a DESCENDANT of the node being
    /// replaced -- that descendant only exists because of the node, so it is
    /// inside the replacement set -- while an edge from the root still has
    /// to be satisfied.
    #[test]
    fn can_replace_skips_an_edge_from_a_descendant() {
        let mut src = MapSource::new();
        let mut resolver = Resolver {
            tree: Tree {
                nodes: vec![
                    Node {
                        name: "root".to_owned(),
                        version: Version::parse("1.0.0").unwrap(),
                        manifest: Value::Object(serde_json::Map::new()),
                        resolved: None,
                        integrity: None,
                        parent: None,
                        children: BTreeMap::new(),
                        edges_out: BTreeMap::new(),
                        is_root: true,
                        dev: false,
                        optional: false,
                    },
                    Node {
                        name: "b".to_owned(),
                        version: Version::parse("1.0.0").unwrap(),
                        manifest: json!({"name": "b"}),
                        resolved: None,
                        integrity: None,
                        parent: Some(0),
                        children: BTreeMap::new(),
                        edges_out: BTreeMap::new(),
                        is_root: false,
                        dev: false,
                        optional: false,
                    },
                    Node {
                        name: "c".to_owned(),
                        version: Version::parse("1.0.0").unwrap(),
                        manifest: json!({"name": "c"}),
                        resolved: None,
                        integrity: None,
                        parent: Some(1),
                        children: BTreeMap::new(),
                        edges_out: BTreeMap::from([(
                            "b".to_owned(),
                            Edge {
                                name: "b".to_owned(),
                                spec: "^1.0.0".to_owned(),
                                range: Some(Range::parse("^1.0.0").unwrap()),
                                kind: EdgeKind::Prod,
                                to: Some(1),
                                from: 2,
                            },
                        )]),
                        is_root: false,
                        dev: false,
                        optional: false,
                    },
                ],
                skipped: Vec::new(),
            },
            source: &mut src,
            env: EngineEnv::none(),
            existing: Vec::new(),
            explicit: BTreeSet::new(),
            given_up: BTreeSet::new(),
            skipped: Vec::new(),
        };
        resolver.tree.nodes[0].children.insert("b".to_owned(), 1);
        resolver.tree.nodes[1].children.insert("c".to_owned(), 2);
        let dep = Node {
            name: "b".to_owned(),
            version: Version::parse("2.0.0").unwrap(),
            manifest: json!({"name": "b"}),
            resolved: None,
            integrity: None,
            parent: None,
            children: BTreeMap::new(),
            edges_out: BTreeMap::new(),
            is_root: false,
            dev: false,
            optional: false,
        };
        // c (a descendant of b) depends on b@^1; replacing b with 2.0.0 does
        // not have to satisfy c's edge -- it is inside the replacement set.
        assert!(
            resolver.can_replace(1, &dep),
            "an edge from a descendant is skipped"
        );
        // An edge from the ROOT into b still blocks a replacement it does
        // not satisfy: the root is not a descendant of b.
        resolver.tree.nodes[0].edges_out.insert(
            "b".to_owned(),
            Edge {
                name: "b".to_owned(),
                spec: "^1.0.0".to_owned(),
                range: Some(Range::parse("^1.0.0").unwrap()),
                kind: EdgeKind::Prod,
                to: Some(1),
                from: 0,
            },
        );
        assert!(
            !resolver.can_replace(1, &dep),
            "an edge from the root is outside the replacement set"
        );
    }

    /// A package that depends on a different version of itself resolves: the
    /// nested copy is placed rather than the resolver looping forever.
    #[test]
    fn a_package_that_depends_on_an_older_self_terminates() {
        let mut src = source(&[("a", &[("2.0.0", &[("a", "^1.0.0")]), ("1.0.0", &[])])]);
        let tree = resolve(
            &root(&[("a", "^2.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .unwrap();
        let top = tree.at_key("node_modules/a").expect("a@2 at the top");
        assert_eq!(tree.nodes[top].version.normalized(), "2.0.0");
        let nested = tree
            .at_key("node_modules/a/node_modules/a")
            .expect("a@1 nested under a@2");
        assert_eq!(tree.nodes[nested].version.normalized(), "1.0.0");
    }

    /// A `devDependencies` entry at the root is resolved and marked dev, so
    /// the entry writer records `dev: true` for it.
    #[test]
    fn a_root_dev_dependency_is_resolved_and_marked() {
        let mut src = source(&[("semver", &[("7.5.0", &[])])]);
        let mut manifest = root(&[]);
        manifest.dev_dependencies = vec![("semver".to_owned(), "^7.5.0".to_owned())];
        let tree = resolve(&manifest, &mut src, &EngineEnv::none(), &[], &[]).unwrap();
        let index = tree.at_key("node_modules/semver").expect("resolved");
        assert!(tree.nodes[index].dev, "a dev dependency is marked dev");
        assert!(!tree.nodes[index].optional);
    }

    /// An optional edge marks the node optional.
    #[test]
    fn an_optional_edge_marks_the_node_optional() {
        let mut src = source(&[("fsevents", &[("2.3.3", &[])])]);
        let mut manifest = root(&[]);
        manifest.optional_dependencies = vec![("fsevents".to_owned(), "^2.3.3".to_owned())];
        let tree = resolve(&manifest, &mut src, &EngineEnv::none(), &[], &[]).unwrap();
        let index = tree.at_key("node_modules/fsevents").expect("resolved");
        assert!(tree.nodes[index].optional);
        assert!(!tree.nodes[index].dev);
    }

    /// A name in both `dependencies` and `devDependencies` is a dev edge, by
    /// npm's load order (dev is loaded last, and the last one wins).
    #[test]
    fn dev_wins_over_prod_for_the_same_name() {
        let mut src = source(&[("ms", &[("2.1.3", &[])])]);
        let mut manifest = root(&[("ms", "^2.1.3")]);
        manifest.dev_dependencies = vec![("ms".to_owned(), "^2.1.3".to_owned())];
        let tree = resolve(&manifest, &mut src, &EngineEnv::none(), &[], &[]).unwrap();
        let index = tree.at_key("node_modules/ms").expect("resolved");
        assert!(
            tree.nodes[index].dev,
            "the dev edge is the one that survives npm's load order"
        );
    }

    /// A name in both `dependencies` and `optionalDependencies` is ONE edge,
    /// and it is the OPTIONAL one: `optionalDependencies` loads after
    /// `dependencies`, so it wins, exactly as npm writes it once (the entry is
    /// `optional: true`, never both flags).
    #[test]
    fn optional_wins_over_prod_so_a_name_is_written_once() {
        let mut src = source(&[("ms", &[("2.1.3", &[])])]);
        let mut manifest = root(&[("ms", "^2.1.3")]);
        manifest.optional_dependencies = vec![("ms".to_owned(), "^2.1.3".to_owned())];
        let tree = resolve(&manifest, &mut src, &EngineEnv::none(), &[], &[]).unwrap();

        // One node, one edge -- not two entries for the same name. The edge
        // is the ROOT's (node 0): `ms` itself has no dependencies.
        let index = tree.at_key("node_modules/ms").expect("resolved");
        assert_eq!(tree.nodes[0].edges_out.len(), 1, "one edge for one name");
        assert_eq!(
            tree.keys()
                .iter()
                .filter(|k| *k == "node_modules/ms")
                .count(),
            1,
            "one entry for one name"
        );
        assert_eq!(
            tree.nodes[0].edges_out["ms"].kind,
            EdgeKind::Optional,
            "the optional kind is the one npm's load order keeps"
        );
        assert!(tree.nodes[index].optional, "and the node is optional");
    }

    /// A tag spec resolves to whatever the tag points at.
    #[test]
    fn a_tag_spec_resolves() {
        let mut src = source(&[("ms", &[("2.1.3", &[])])]);
        let tree = resolve(
            &root(&[("ms", "latest")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(tree.nodes[1].version.normalized(), "2.1.3");
    }

    /// An exact version spec resolves to exactly that version.
    #[test]
    fn an_exact_version_spec_resolves_exactly() {
        let mut src = source(&[("ms", &[("2.1.0", &[]), ("2.1.3", &[])])]);
        let tree = resolve(
            &root(&[("ms", "2.1.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(tree.nodes[1].version.normalized(), "2.1.0");
    }

    /// A diamond whose two arms want the same version hoists to one copy: the
    /// dedup case, which is the common one in a real tree.
    #[test]
    fn a_diamond_with_one_version_hoists_once() {
        let mut src = source(&[
            ("left", &[("1.0.0", &[("shared", "^1.0.0")])]),
            ("right", &[("1.0.0", &[("shared", "^1.0.0")])]),
            ("shared", &[("1.5.0", &[])]),
        ]);
        let tree = resolve(
            &root(&[("left", "^1.0.0"), ("right", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(
            keys(&tree),
            [
                "",
                "node_modules/left",
                "node_modules/right",
                "node_modules/shared"
            ],
            "one shared copy at the top"
        );
    }

    /// A REPLACE detaches the node it replaced, so the replaced version is
    /// gone from the tree AND from the keys -- the bug class that a stale
    /// parent link or a live-but-unreachable node would reintroduce.
    #[test]
    fn a_replaced_node_is_detached_and_loses_its_key() {
        // root wants b@2; a wants b@1, so b@1 is nested under a. Then the
        // root's own edge is satisfied by the top-level b@2, and the nested
        // copy must remain exactly one node -- nothing orphaned in `nodes`.
        let mut src = source(&[
            ("a", &[("1.0.0", &[("b", "^1.0.0")])]),
            ("b", &[("1.0.0", &[]), ("2.0.0", &[])]),
        ]);
        let tree = resolve(
            &root(&[("a", "^1.0.0"), ("b", "^2.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .unwrap();

        // Every key the tree reports must belong to a LIVE node: a detached
        // node that still produced a key would duplicate a lockfile entry.
        let keys = tree.keys();
        let mut sorted = keys.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), keys.len(), "no duplicate keys: {keys:?}");

        // And the node count equals the live set: nothing detached is
        // reachable, so no key came from an orphan.
        assert_eq!(
            tree.live().len(),
            keys.len(),
            "every key is a live node and every live node has a key"
        );
    }

    /// An explicit request replaces a satisfying version already in the tree;
    /// a transitive edge does not. This is the `explicitRequest` distinction,
    /// and it is the difference between `oam add foo@2` working and it
    /// silently keeping foo@1.
    #[test]
    fn an_explicit_request_replaces_a_satisfying_version() {
        let mut src = source(&[("ms", &[("2.1.0", &[]), ("2.1.3", &[])])]);

        // Pinned at 2.1.0, which satisfies ^2.1.0 -- so a non-explicit run
        // keeps the pin (proved by the sibling test).
        let pinned = [Pin::new("ms", "2.1.0")];

        // Explicitly asked for: the pin is replaced by a fresh pick (2.1.3),
        // because the user named it.
        let tree = resolve(
            &root(&[("ms", "^2.1.0")]),
            &mut src,
            &EngineEnv::none(),
            &pinned,
            &["ms".to_owned()],
        )
        .unwrap();
        let index = tree.at_key("node_modules/ms").expect("placed");
        assert_eq!(
            tree.nodes[index].version.normalized(),
            "2.1.3",
            "an explicit request takes the newest satisfying version"
        );
    }

    /// An explicit name only forces replacement for the edge the user
    /// expressed. A transitive edge on the same name must still keep a
    /// satisfying version, or `oam add` would churn unrelated subtrees.
    #[test]
    fn explicitness_does_not_reach_a_transitive_edge() {
        // root -> a@1 -> c@1, and root also pins c@1 via `existing`. Naming
        // `a` explicitly must not force c to a newer version.
        let mut src = source(&[
            ("a", &[("1.0.0", &[("c", "^1.0.0")])]),
            ("c", &[("1.0.0", &[]), ("1.5.0", &[])]),
        ]);
        let tree = resolve(
            &root(&[("a", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[Pin::new("c", "1.0.0")],
            &["a".to_owned()],
        )
        .unwrap();
        let index = tree.at_key("node_modules/c").expect("c is placed");
        assert_eq!(
            tree.nodes[index].version.normalized(),
            "1.0.0",
            "naming `a` must not move the transitive `c`"
        );
    }

    // ── Peers ───────────────────────────────────────────────────────────

    /// A source built from full version records, so a package can declare
    /// peers (required or optional). The `publish` helper above cannot, which
    /// is why every peer test uses this one.
    fn peer_source(packages: &[(&str, &[VersionRecord<'_>])]) -> MapSource {
        let mut source = MapSource::new();
        for (name, versions) in packages {
            source.publish_full(name, versions);
        }
        source
    }

    /// A required peer IS placed, at the top level, beside its dependent. The
    /// crate used to claim peers were "recorded but not placed"; they are in
    /// fact placed, and this pins that.
    #[test]
    fn a_required_peer_is_placed_beside_its_dependent() {
        let mut src = peer_source(&[
            ("a", &[("1.0.0", &[], &[("ms", "^2.0.0", false)])]),
            ("ms", &[("2.1.3", &[], &[])]),
        ]);
        let tree = resolve(
            &root(&[("a", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .expect("a required peer resolves");
        // The peer is hoisted to the top, the same level as `a` -- a peer
        // cannot go INSIDE the node that peers on it, so it lands at or above.
        assert_eq!(keys(&tree), ["", "node_modules/a", "node_modules/ms"]);
        let a = tree.at_key("node_modules/a").expect("a");
        let ms = tree.at_key("node_modules/ms").expect("ms");
        // Node's own resolution from `a` finds the peer.
        assert_eq!(tree.resolve_name(a, "ms"), Some(ms));
        let edge = &tree.nodes[a].edges_out["ms"];
        assert_eq!(edge.kind, EdgeKind::Peer);
        assert_eq!(edge.to, Some(ms), "the peer edge is resolved");
    }

    /// A required peer nothing can satisfy is refused by name. This is the
    /// npm `ERESOLVE` case, which oam reports as a `NoMatch` naming the
    /// package and range.
    #[test]
    fn an_unsatisfiable_required_peer_is_refused() {
        let mut src = peer_source(&[
            ("a", &[("1.0.0", &[], &[("ms", "^2.0.0", false)])]),
            ("ms", &[("1.0.0", &[], &[])]), // only 1.x exists
        ]);
        match resolve(
            &root(&[("a", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        ) {
            Err(ResolveError::NoMatch { name, spec }) => {
                assert_eq!(name, "ms");
                assert_eq!(spec, "^2.0.0");
            }
            other => panic!("expected a NoMatch for the peer, got {other:?}"),
        }
    }

    /// An OPTIONAL peer that nothing can satisfy is NOT fatal: it is a
    /// constraint the tree may leave unsatisfied. Before the optional split
    /// this hard-failed, which made a real project that optional-peers on an
    /// absent tool uninstallable.
    #[test]
    fn an_unsatisfiable_optional_peer_is_left_out() {
        let mut src = peer_source(&[
            ("a", &[("1.0.0", &[], &[("ms", "^2.0.0", true)])]),
            ("ms", &[("1.0.0", &[], &[])]), // only 1.x, which ^2.0.0 excludes
        ]);
        let tree = resolve(
            &root(&[("a", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .expect("an optional peer is not a requirement");
        assert_eq!(keys(&tree), ["", "node_modules/a"]);
    }

    /// A missing optional peer is NOT fetched, even when the registry could
    /// satisfy it -- and the registry is never even asked about it. npm's
    /// `#problemEdges` skips a missing `peerOptional` edge (unless explicitly
    /// requested), and `#loadPeerSet` leaves one alone when the tree has no
    /// provider for the name at all. Placing it eagerly drags the whole
    /// optional-peer subtree into the lockfile -- and because `calc-dep-flags`
    /// leaves a node reached only by an optional peer `extraneous` (which
    /// suppresses `optional`), its platform packages would be installed as
    /// *required*. Measured against npm 11 on a `vite` / `vitest` / `tsup`
    /// project: npm writes no `jsdom`, `sass`, or `@swc/core`, and oam now
    /// agrees.
    #[test]
    fn a_missing_optional_peer_is_not_fetched() {
        let mut src = RecordingSource::new(peer_source(&[
            ("a", &[("1.0.0", &[], &[("ms", "^2.0.0", true)])]),
            ("ms", &[("2.1.3", &[], &[])]),
        ]));
        let tree = resolve(
            &root(&[("a", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .expect("a missing optional peer is not an error");
        assert_eq!(
            keys(&tree),
            ["", "node_modules/a"],
            "the registry has ms, but the optional peer is not fetched"
        );
        assert!(
            !src.requests.iter().any(|name| name == "ms"),
            "the packument for the optional peer was never requested: {:?}",
            src.requests
        );
    }

    /// A provider already in scope that SATISFIES an optional peer is linked
    /// with no registry round trip for that peer.
    #[test]
    fn a_satisfied_optional_peer_does_not_refetch_its_provider() {
        let mut src = RecordingSource::new(peer_source(&[
            ("a", &[("1.0.0", &[], &[("ms", "^2.0.0", true)])]),
            ("ms", &[("2.1.3", &[], &[])]),
        ]));
        let tree = resolve(
            &root(&[("a", "^1.0.0"), ("ms", "^2.1.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .expect("the present provider satisfies the optional peer");
        let a = tree.at_key("node_modules/a").expect("a");
        let ms = tree.at_key("node_modules/ms").expect("ms");
        assert_eq!(tree.nodes[a].edges_out["ms"].to, Some(ms));
        assert_eq!(
            src.requests.iter().filter(|name| *name == "ms").count(),
            1,
            "the optional peer linked to the provider without a second fetch: {:?}",
            src.requests
        );
    }

    /// A [`ManifestSource`] wrapper that records every packument name requested,
    /// so a test can assert that a skipped edge never reached the registry.
    struct RecordingSource<S> {
        inner: S,
        requests: Vec<String>,
    }

    impl<S: ManifestSource> RecordingSource<S> {
        fn new(inner: S) -> Self {
            RecordingSource {
                inner,
                requests: Vec::new(),
            }
        }
    }

    impl<S: ManifestSource> ManifestSource for RecordingSource<S> {
        fn packument(&mut self, name: &str) -> Result<Value, ResolveError> {
            self.requests.push(name.to_owned());
            self.inner.packument(name)
        }
    }

    /// An optional peer IS linked when a provider for the name is already in
    /// the tree and satisfies it -- a root dependency, or another package's
    /// dependency, counts as the provider. Optional means "may be absent",
    /// not "never present".
    #[test]
    fn an_optional_peer_is_satisfied_by_a_present_provider() {
        let mut src = peer_source(&[
            ("a", &[("1.0.0", &[], &[("ms", "^2.0.0", true)])]),
            ("ms", &[("2.1.3", &[], &[])]),
        ]);
        let tree = resolve(
            &root(&[("a", "^1.0.0"), ("ms", "^2.1.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .expect("the present provider satisfies the optional peer");
        assert_eq!(keys(&tree), ["", "node_modules/a", "node_modules/ms"]);
        let a = tree.at_key("node_modules/a").expect("a");
        let ms = tree.at_key("node_modules/ms").expect("ms");
        let edge = &tree.nodes[a].edges_out["ms"];
        assert_eq!(edge.kind, EdgeKind::PeerOptional);
        assert_eq!(
            edge.to,
            Some(ms),
            "the optional peer points at the provider"
        );
    }

    /// A present but INCOMPATIBLE provider for an optional peer does not fail
    /// the resolve and does not get displaced: the edge is given up on and
    /// stays unresolved. oam is deliberately lenient here -- npm 11 exits
    /// `ERESOLVE` for this graph (`Conflicting peer dependency: ms@2.0.0 /
    /// peerOptional ms@"^2.0.0" from a@1.0.0`).
    #[test]
    fn a_present_incompatible_optional_peer_provider_is_tolerated() {
        // ms@2.0.0 is on the registry too: the give-up must not fetch it, and
        // must not nest it anywhere either.
        let mut src = peer_source(&[
            ("a", &[("1.0.0", &[], &[("ms", "^2.0.0", true)])]),
            ("ms", &[("1.0.0", &[], &[]), ("2.0.0", &[], &[])]),
        ]);
        let tree = resolve(
            &root(&[("a", "^1.0.0"), ("ms", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .expect("an optional peer conflict with a present provider is not fatal");
        assert_eq!(
            keys(&tree),
            ["", "node_modules/a", "node_modules/ms"],
            "no compatible peer is fetched or nested for an incompatible provider"
        );
        let a = tree.at_key("node_modules/a").expect("a is placed");
        let ms = tree.at_key("node_modules/ms").expect("root's ms is placed");
        assert_eq!(tree.nodes[ms].version.normalized(), "1.0.0");
        // The root's ms@1 stays: the optional peer does not displace a
        // required dependency.
        let edge = &tree.nodes[a].edges_out["ms"];
        assert_eq!(
            edge.to, None,
            "an incompatible optional peer is given up on, not pointed at the wrong version"
        );
    }

    /// An optional peer never places a node, even when the name is provided
    /// somewhere in the tree by an INCOMPATIBLE version and a compatible one
    /// could be nested beside the dependent's ancestor. Before this rule, oam
    /// nested `ms@2` under `b` here via the optional-peer edge -- which the
    /// flag pass then wrote `extraneous: true` (so the installer skips it and
    /// the lockfile names a package `node_modules` never gets). npm 11 exits
    /// `ERESOLVE` on this graph; oam is deliberately lenient and gives the
    /// edge up.
    #[test]
    fn an_optional_peer_is_not_nested_beside_an_incompatible_provider() {
        let mut src = peer_source(&[
            ("b", &[("1.0.0", &[("a", "^2.0.0")], &[])]),
            (
                "a",
                &[
                    ("1.0.0", &[], &[("ms", "^2.0.0", true)]),
                    ("2.0.0", &[], &[("ms", "^2.0.0", true)]),
                ],
            ),
            ("ms", &[("1.0.0", &[], &[]), ("2.0.0", &[], &[])]),
        ]);
        let tree = resolve(
            &root(&[("a", "^1.0.0"), ("b", "^1.0.0"), ("ms", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .expect("the optional peer is given up on, not nested");
        assert_eq!(
            keys(&tree),
            [
                "",
                "node_modules/a",
                "node_modules/b",
                "node_modules/b/node_modules/a",
                "node_modules/ms"
            ],
            "no ms@2 anywhere: not at the top, not nested under b"
        );
        for key in ["node_modules/a", "node_modules/b/node_modules/a"] {
            let a = tree.at_key(key).expect(key);
            assert_eq!(
                tree.nodes[a].edges_out["ms"].to, None,
                "{key}: the optional peer edge stays unresolved against the incompatible root ms"
            );
        }
    }

    /// An optional peer whose name no provider has yet is given up on; when a
    /// DIFFERENT edge later places a satisfying provider, the fixpoint clears
    /// `given_up` (`build`'s `tree_changed` branch) and the optional edge is
    /// re-offered and LINKS to that provider. root -> a (optional peer ms@^2)
    /// and root -> z -> ms@^2: the root's `z` edge is placed first, then `a`'s
    /// optional edge and `z`'s `ms` edge tie on (depth 1, name "ms") and the
    /// stable order offers `a`'s first, with no provider in scope yet.
    #[test]
    fn an_optional_peer_given_up_early_links_once_a_provider_lands() {
        let mut src = peer_source(&[
            ("a", &[("1.0.0", &[], &[("ms", "^2.0.0", true)])]),
            ("z", &[("1.0.0", &[("ms", "^2.0.0")], &[])]),
            ("ms", &[("2.0.0", &[], &[])]),
        ]);
        let tree = resolve(
            &root(&[("a", "^1.0.0"), ("z", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .expect("an optional peer given up on is retried once a provider lands");
        assert_eq!(
            keys(&tree),
            ["", "node_modules/a", "node_modules/ms", "node_modules/z"]
        );
        let a = tree.at_key("node_modules/a").expect("a");
        let ms = tree.at_key("node_modules/ms").expect("ms");
        assert_eq!(
            tree.nodes[a].edges_out["ms"].to,
            Some(ms),
            "the re-offered optional edge links to the provider that landed later"
        );
    }

    /// A peer is never nested INSIDE the node that peers on it -- the whole
    /// point of `deepest_nesting_target` walking up past a peer edge.
    #[test]
    fn a_peer_is_never_nested_under_its_dependent() {
        // root -> b -> a, and a peers on ms: even though a is one level down,
        // its peer hoists to the TOP rather than under a or under b.
        let mut src = peer_source(&[
            ("b", &[("1.0.0", &[("a", "^1.0.0")], &[])]),
            ("a", &[("1.0.0", &[], &[("ms", "^2.0.0", false)])]),
            ("ms", &[("2.1.3", &[], &[])]),
        ]);
        let tree = resolve(
            &root(&[("b", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .expect("resolves");
        assert!(
            tree.at_key("node_modules/ms").is_some(),
            "the peer lands at the top: {:?}",
            keys(&tree)
        );
        assert!(
            tree.at_key("node_modules/a/node_modules/ms").is_none(),
            "and never under its dependent: {:?}",
            keys(&tree)
        );
        assert!(
            tree.at_key("node_modules/b/node_modules/ms").is_none(),
            "nor under an ancestor of the dependent: {:?}",
            keys(&tree)
        );
    }

    /// An optional peer whose name ends up owned by an incompatible provider
    /// is given up on and the fixpoint still terminates. `next_problem_edge`
    /// keeps selecting the edge until it is recorded in `given_up`, so a
    /// missed record here HANGS rather than failing, which no other test in
    /// this module would catch (a hang is not an assertion failure).
    ///
    /// The graph: `a` optional-peers on `ms@^2`, and `b` REQUIRED-peers on
    /// `ms@^1`. Only `ms@1` exists. If the optional edge is offered before
    /// `b`'s required peer places `ms@1`, it is given up on at once (no
    /// provider in scope); the required peer's placement clears `given_up`
    /// and the optional edge is re-offered, now against a present
    /// incompatible provider, and given up on again. Either order ends with
    /// the optional edge recorded in `given_up`.
    #[test]
    fn an_unplaceable_optional_peer_terminates_the_fixpoint() {
        let mut src = peer_source(&[
            ("a", &[("1.0.0", &[], &[("ms", "^2.0.0", true)])]),
            ("b", &[("1.0.0", &[], &[("ms", "^1.0.0", false)])]),
            ("ms", &[("1.0.0", &[], &[])]),
        ]);
        // This must RETURN. A missing `given_up` record spins `build()` here.
        let tree = resolve(
            &root(&[("a", "^1.0.0"), ("b", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .expect("the fixpoint terminates: the optional peer is left out");
        // The optional peer did not land: ^2 cannot be satisfied by ms@1.
        assert!(
            tree.at_key("node_modules/ms").is_some(),
            "the required peer's ms@1 is placed: {:?}",
            keys(&tree)
        );
        let ms = tree.at_key("node_modules/ms").expect("ms");
        assert_eq!(
            tree.nodes[ms].version.normalized(),
            "1.0.0",
            "the version the required peer needs, not the optional one"
        );
        // And the package that optional-peers on it is still installed: an
        // unsatisfiable optional peer must not take its dependent with it.
        assert!(
            tree.at_key("node_modules/a").is_some(),
            "the optional-peer's dependent is still placed: {:?}",
            keys(&tree)
        );
        assert!(
            tree.at_key("node_modules/b").is_some(),
            "and so is the required one's: {:?}",
            keys(&tree)
        );
    }

    // ── Root peerDependenciesMeta ───────────────────────────────────────

    /// `from_manifest` reads `peerDependenciesMeta` the same way `load_edges`
    /// does: only an object with boolean `optional: true` marks a peer
    /// optional, a meta entry for a name that is not a peer is ignored, and a
    /// `peerDependenciesMeta` that is not an object is ignored as a whole.
    #[test]
    fn the_root_reads_peer_dependencies_meta() {
        let manifest = json!({
            "name": "root",
            "version": "1.0.0",
            "peerDependencies": {
                "required": "^1.0.0",
                "opt": "^2.0.0",
                "off": "^3.0.0",
                "stringly": "^4.0.0"
            },
            "peerDependenciesMeta": {
                "required": { "optional": false },
                "opt": { "optional": true },
                "off": { "optional": false },
                "stringly": { "optional": "true" },
                "not-a-peer": { "optional": true }
            }
        });
        let root = RootManifest::from_manifest(&manifest).expect("a resolvable root");
        assert_eq!(
            root.optional_peers.iter().cloned().collect::<Vec<_>>(),
            vec!["opt".to_owned()],
            "only a peer whose meta entry says optional: true is optional"
        );

        let not_an_object = json!({
            "name": "root",
            "peerDependencies": { "ms": "^2.0.0" },
            "peerDependenciesMeta": ["ms"]
        });
        let root = RootManifest::from_manifest(&not_an_object).expect("a resolvable root");
        assert!(root.optional_peers.is_empty());

        let meta_without_peer = json!({
            "name": "root",
            "peerDependenciesMeta": { "ms": { "optional": true } }
        });
        let root = RootManifest::from_manifest(&meta_without_peer).expect("a resolvable root");
        assert!(
            root.optional_peers.is_empty(),
            "a meta entry for a name that is not a peer has no peer edge to soften"
        );
    }

    /// A root optional peer is never fetched, like a transitive one -- and the
    /// registry is never asked about it. Before root `peerDependenciesMeta` was
    /// read this was a required `Peer` edge, so `oam update` fetched `ms@2` and
    /// wrote it `extraneous: true` while installing nothing (npm 11 leaves
    /// `node_modules` empty and asks for no packument).
    #[test]
    fn a_root_optional_peer_is_not_fetched() {
        let mut src = RecordingSource::new(peer_source(&[("ms", &[("2.1.3", &[], &[])])]));
        let tree = resolve(
            &root_with_peers(&[("ms", "^2.0.0", true)]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .expect("a missing optional peer is not an error");
        assert_eq!(
            keys(&tree),
            [""],
            "nothing is installed for an optional peer"
        );
        assert!(
            !src.requests.iter().any(|name| name == "ms"),
            "the packument for the optional peer was never requested: {:?}",
            src.requests
        );
        let edge = &tree.nodes[0].edges_out["ms"];
        assert_eq!(
            edge.kind,
            EdgeKind::PeerOptional,
            "the root's peer edge is optional"
        );
        assert_eq!(edge.to, None, "and left unresolved");
    }

    /// A root optional peer links to a provider the project already asks for.
    #[test]
    fn a_root_optional_peer_links_to_a_root_dependency() {
        let mut src = peer_source(&[("ms", &[("2.1.3", &[], &[])])]);
        let mut root = root(&[("ms", "^2.0.0")]);
        root.peer_dependencies = vec![("ms".to_owned(), "^2.0.0".to_owned())];
        let tree = resolve(&root, &mut src, &EngineEnv::none(), &[], &[])
            .expect("a present provider satisfies the optional peer");
        assert_eq!(keys(&tree), ["", "node_modules/ms"]);
        let ms = tree.at_key("node_modules/ms").expect("ms");
        // The named dependency group loaded after the peer group wins, so the
        // root edge is a hard `Prod` edge and a provider is installed for it.
        let edge = &tree.nodes[0].edges_out["ms"];
        assert_eq!(edge.kind, EdgeKind::Prod);
        assert_eq!(edge.to, Some(ms));
    }

    /// The named dependency groups still win over an optional peer of the same
    /// name: `dependencies` loads after `peerDependencies`, so the name is a
    /// hard request that fetches a provider (measured: npm 11 installs `ms@2`
    /// here).
    #[test]
    fn a_root_optional_peer_also_in_dependencies_stays_a_hard_edge() {
        let mut src = RecordingSource::new(peer_source(&[("ms", &[("2.0.0", &[], &[])])]));
        let mut root = root(&[("ms", "^2.0.0")]);
        root.peer_dependencies = vec![("ms".to_owned(), "^2.0.0".to_owned())];
        root.optional_peers.insert("ms".to_owned());
        let tree = resolve(&root, &mut src, &EngineEnv::none(), &[], &[])
            .expect("a hard request is resolved");
        assert_eq!(
            keys(&tree),
            ["", "node_modules/ms"],
            "the dependency group wins: ms is fetched and placed"
        );
        assert_eq!(
            tree.nodes[0].edges_out["ms"].kind,
            EdgeKind::Prod,
            "the last group loaded decides the kind"
        );
    }

    /// A required root peer is still placed: only `peerDependenciesMeta` marks
    /// a peer optional, and without it the root edge is a hard requirement
    /// (npm 11 fetches and installs `ms@2` here).
    #[test]
    fn a_root_required_peer_is_still_placed() {
        let mut src = RecordingSource::new(peer_source(&[("ms", &[("2.0.0", &[], &[])])]));
        let tree = resolve(
            &root_with_peers(&[("ms", "^2.0.0", false)]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        )
        .expect("a required peer resolves");
        assert_eq!(keys(&tree), ["", "node_modules/ms"]);
        let edge = &tree.nodes[0].edges_out["ms"];
        assert_eq!(edge.kind, EdgeKind::Peer);
        assert!(edge.to.is_some());
    }

    /// An explicitly requested root optional peer IS fetched -- `oam add ms`
    /// passes the name as explicit, which is npm's `explicitRequest` (npm 11
    /// installs `ms@2` and marks the entry `extraneous: true` on this graph;
    /// oam's installer skips an extraneous entry on a later run).
    #[test]
    fn an_explicit_root_optional_peer_is_fetched() {
        let mut src = RecordingSource::new(peer_source(&[("ms", &[("2.0.0", &[], &[])])]));
        let tree = resolve(
            &root_with_peers(&[("ms", "^2.0.0", true)]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &["ms".to_owned()],
        )
        .expect("an explicitly requested optional peer is fetched");
        assert_eq!(keys(&tree), ["", "node_modules/ms"]);
        let ms = tree.at_key("node_modules/ms").expect("ms");
        let edge = &tree.nodes[0].edges_out["ms"];
        assert_eq!(edge.kind, EdgeKind::PeerOptional);
        assert_eq!(edge.to, Some(ms));
    }

    /// A root optional peer whose range nothing satisfies is skipped, and a
    /// registry error is still reported: only an unsatisfiable range is
    /// tolerated, not an unreachable registry.
    #[test]
    fn a_root_optional_peer_with_no_matching_version_is_left_out() {
        let mut src = peer_source(&[("ms", &[("1.0.0", &[], &[])])]);
        let tree = resolve(
            &root_with_peers(&[("ms", "^2.0.0", true)]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &["ms".to_owned()],
        )
        .expect("an optional peer with no matching version is not fatal");
        assert_eq!(keys(&tree), [""]);
    }

    /// The mirror: a REQUIRED peer with nowhere to go is a `NoMatch` naming the
    /// peer, not a silent omission. Same graph, `optional: true` flipped off --
    /// which is the whole point, because it proves the required/optional
    /// asymmetry is real rather than asserted in a comment.
    #[test]
    fn an_unplaceable_required_peer_is_refused() {
        let mut src = peer_source(&[
            ("a", &[("1.0.0", &[], &[("ms", "^2.0.0", false)])]),
            ("b", &[("1.0.0", &[], &[("ms", "^1.0.0", false)])]),
            ("ms", &[("1.0.0", &[], &[])]),
        ]);
        match resolve(
            &root(&[("a", "^1.0.0"), ("b", "^1.0.0")]),
            &mut src,
            &EngineEnv::none(),
            &[],
            &[],
        ) {
            Err(ResolveError::NoMatch { name, spec }) => {
                assert_eq!(name, "ms", "the refusal names the peer");
                assert_eq!(spec, "^2.0.0", "and the range that could not be met");
            }
            other => panic!("a required peer with nowhere to go must be refused, got {other:?}"),
        }
    }
}
