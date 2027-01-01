//! Package management building blocks for oam.
//!
//! This crate holds the pieces `oam add`, `oam remove`, `oam update` and a
//! lockfile-writing `oam install` are built from.
//!
//! The document layer reads and writes `package-lock.json` and `package.json`
//! without disturbing a single byte the caller did not ask to change:
//!
//! * [`json`] -- a lossless JSON document: every token and every run of
//!   whitespace of the source is kept, so an unedited document writes back
//!   byte-for-byte, and an edit rewrites only what it touches.
//! * [`collate`] -- the string comparison npm sorts keys with
//!   (`localeCompare(_, 'en')`), owned and proven for printable ASCII.
//! * [`lockdoc`] -- `package-lock.json` (lockfileVersion 3) on top of
//!   [`json`], with typed accessors and npm's canonical key order for
//!   anything new.
//! * [`manifest`] -- `package.json` on top of [`json`], with the dependency
//!   edits a package manager makes.
//! * [`atomic`] -- write-to-temp-then-rename, so a failed write never leaves
//!   half a lockfile behind.
//!
//! The resolver's vocabulary lives alongside it:
//!
//! * [`semver`] -- versions and ranges with node-semver's behaviour.
//! * [`spec`] -- what a dependency specifier (`name@range`, an alias, a git
//!   URL, a path) is, as npm-package-arg classifies it, and npm's
//!   package-name rules.
//!
//! And the pieces that turn a name into a version and then into an entry:
//!
//! * [`registry`] -- fetching a packument over HTTP and decoding it. The one
//!   part of this crate that does network I/O, and it does no more than that:
//!   it is handed a client, it fetches, it parses -- revalidating against
//!   [`packument_cache`] with `If-None-Match` when a cache dir is supplied.
//! * [`packument_cache`] -- the ETag packument disk cache: a packument a
//!   registry already served, kept with its validator so a later run gets a
//!   `304 Not Modified` instead of the body.
//! * [`npmrc`] -- where the registry is and what credential to send it: an
//!   owned subset of npm's `.npmrc` (a project file over a user file,
//!   `${VAR}` expansion, `@scope:registry`, and tokens scoped to a URL prefix
//!   so a private host's credential never reaches a different one).
//! * [`pick`] -- choosing which published version a spec names, as
//!   npm-pick-manifest does.
//! * [`entry`] -- writing one `packages` entry from a picked manifest, as
//!   npm's `metaFromNode` does.
//! * [`remove`] -- dropping a package from both documents: the root edges,
//!   the now-unreachable nodes, and the recomputed flags. Its flag walk is
//!   also what the lockfile writer uses ([`remove::entry_dep_flags`]), because
//!   the `peer` and `extraneous` flags are a property of the whole graph.
//! * [`update`] -- re-resolving inside the ranges `package.json` already
//!   declares: which pins to drop, and what moved. No algorithm of its own --
//!   an update is an install with the pins for the named packages dropped, so
//!   the resolver re-picks exactly those and leaves the rest alone.
//! * [`resolve`] -- npm's hoisting algorithm: which package goes at which
//!   depth in the `node_modules` tree. It plans a tree and never touches the
//!   disk.
//!
//! The one thing this crate does not do is *reify*: extracting tarballs,
//! linking bins and running lifecycle scripts is `oam_loader`'s installer,
//! which every package command drives so there is one implementation of
//! putting files on disk.
//!
//! # What is refused, by name
//!
//! Workspaces, `file:`/link dependencies, git and remote-tarball specs,
//! `npm:` aliases, and peer dependencies that genuinely conflict. Each is a
//! shape this crate cannot model faithfully, and a half-handled one would
//! produce a tree that looks right and resolves wrong.
//!
//! A root spec that names one of these is refused by the resolver and by
//! `oam add` at the CLI. A *transitive* spec the resolver cannot model (git,
//! tarball, `file:`, alias) is skipped rather than failing the resolve, and is
//! recorded in [`resolve::Tree::skipped`] so callers can warn about it.
//!
//! Peers themselves ARE handled: [`resolve`] places a peer edge at or above
//! its dependent, reads `peerDependenciesMeta` so an optional peer is a
//! constraint it may leave unsatisfied -- and one it never places a node for:
//! like npm, a missing optional peer is skipped, a provider already in scope
//! satisfies it when the range matches, and a present but incompatible
//! provider is given up on (lenient where npm 11 exits `ERESOLVE`) -- and
//! records the `peer` flag through
//! [`remove`]'s flag computation. What is not modelled is npm's *peer-set*
//! co-placement -- placing a dependent together with all of its peers as one
//! unit -- and its `override`/`--force` conflict resolution, so a pair of
//! peers that genuinely disagree is refused rather than resolved. A
//! conflict-free peer graph, which is the common case, resolves as npm does.

#![forbid(unsafe_code)]

pub mod atomic;
pub mod collate;
pub mod entry;
pub mod json;
pub mod lockdoc;
pub mod manifest;
pub mod npmrc;
pub mod packument_cache;
pub mod pick;
pub mod plan;
pub mod registry;
pub mod remove;
pub mod resolve;
pub mod save;
pub mod semver;
pub mod spec;
pub mod update;
