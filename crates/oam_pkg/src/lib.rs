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
//! Nothing here talks to a registry, resolves a version or touches
//! `node_modules`; those are the resolver's and the reifier's jobs, built on
//! top of these pieces.

#![forbid(unsafe_code)]

pub mod atomic;
pub mod collate;
pub mod json;
pub mod lockdoc;
pub mod manifest;
pub mod pick;
pub mod remove;
pub mod semver;
pub mod spec;
