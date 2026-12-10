//! A fake npm registry for tests.
//!
//! Declare a [`Universe`] of packages, start a [`Registry`] over it, point
//! the code under test at [`Registry::url`], and assert on both what came
//! back and what was asked ([`Registry::requests`]). Everything runs in the
//! test process over loopback HTTP/1.1; nothing touches the network, the
//! file system, or an installed node or npm.
//!
//! ```
//! use oam_test_registry::{Behaviors, Fault, PackageVersion, Registry, Route, Universe};
//!
//! let mut universe = Universe::new();
//! universe
//!     .publish("left-pad", PackageVersion::new("1.3.0").license("WTFPL"))?
//!     .publish(
//!         "@acme/cli",
//!         PackageVersion::new("2.0.0")
//!             .dependency("left-pad", "^1.3.0")
//!             .bin("acme", "bin/acme.js")
//!             .executable("bin/acme.js", "#!/usr/bin/env node\n"),
//!     )?;
//!
//! let registry = Registry::start_with(
//!     universe,
//!     Behaviors::new()
//!         .etag(Route::Packuments)
//!         .require_token(Route::scope("@acme"), "s3cret")
//!         .inject(Route::packument("left-pad"), Fault::ServerError, 1),
//! )?;
//!
//! // ... run the resolver or `oam install` against `registry.url()` ...
//!
//! // Later, while the server is still up:
//! registry.publish("left-pad", PackageVersion::new("1.4.0"))?;
//! assert_eq!(registry.packument_fetches("left-pad"), 0);
//! # Ok::<(), oam_test_registry::RegistryError>(())
//! ```
//!
//! # What it serves
//!
//! | Request | Answer |
//! |---|---|
//! | `GET /<name>`, `GET /@scope%2f<name>`, `GET /@scope/<name>` | the packument: abbreviated (`application/vnd.npm.install-v1+json`) when `Accept` prefers that type, full (`application/json`) otherwise |
//! | `GET /<name>/<version-or-tag>` | the full document of one version |
//! | `GET /<name>/-/<file>-<version>.tgz` | the tarball bytes, always identity-encoded |
//! | anything else, or an unknown package or version | `404` with `{"error": "..."}` |
//! | any method other than `GET` | `405` |
//!
//! `dist.tarball` URLs point back at the same server, and `dist.integrity`
//! and `dist.shasum` are computed from the bytes it serves.
//!
//! # Determinism
//!
//! A tarball's bytes -- and so its integrity -- are a function of the
//! declared name, version, manifest fields and files, and of nothing else:
//! the archive is written by this crate with fixed header fields and without
//! a compressor (see the notes in `tarball.rs`). The same declaration gives
//! the same `sha512-...` string on every platform and across dependency
//! upgrades, so it is safe to check such a string into a fixture. Publish
//! times and dist-tags live in the packument only and do not affect it.
//!
//! # Opt-in behaviours
//!
//! [`Behaviors`] switches on, per [`Route`]: gzip-encoded packuments (only
//! for requests that offer gzip), `ETag` and `304` revalidation, a required
//! bearer token, tarball redirects to a second origin, and injected
//! [`Fault`]s (500, 429 with `Retry-After`, a connection dropped mid-body, a
//! slow response) for a chosen number of requests.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod error;
mod http;
mod server;
mod tarball;
mod universe;

pub use error::RegistryError;
pub use server::{Behaviors, Fault, Origin, RecordedRequest, Registry, RequestKind, Route};
pub use universe::{PackageVersion, Universe};
