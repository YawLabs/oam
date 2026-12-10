//! The one error type of the crate.

/// Everything that can go wrong while declaring a package universe or
/// starting a registry.
///
/// A fake registry that quietly accepts a malformed declaration produces
/// tests that pass for the wrong reason, so every rejected input has its own
/// variant and nothing is repaired or ignored.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RegistryError {
    /// The package name is not a name the registry protocol can route.
    #[error("invalid package name {name:?}: {reason}")]
    InvalidPackageName {
        /// The rejected name.
        name: String,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// The version is not a plain semantic version.
    #[error("invalid version {version:?}: {reason}")]
    InvalidVersion {
        /// The rejected version.
        version: String,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// The dist-tag cannot be used as a tag.
    #[error("invalid dist-tag {tag:?}: {reason}")]
    InvalidDistTag {
        /// The rejected tag.
        tag: String,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// That exact version of the package was published before. A registry
    /// never replaces a published version, and neither does this one.
    #[error("{name}@{version} is already published")]
    DuplicateVersion {
        /// The package.
        name: String,
        /// The version published twice.
        version: String,
    },
    /// The package is not in the universe.
    #[error("unknown package {name:?}")]
    UnknownPackage {
        /// The missing package.
        name: String,
    },
    /// The package exists but that version of it does not.
    #[error("unknown version {name}@{version}")]
    UnknownVersion {
        /// The package.
        name: String,
        /// The missing version.
        version: String,
    },
    /// A tarball file path that cannot be stored under `package/`.
    #[error("invalid tarball file path {path:?}: {reason}")]
    InvalidFilePath {
        /// The rejected path.
        path: String,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// An extra manifest field named a key that has a dedicated builder
    /// method or that the registry computes itself.
    #[error("manifest field {field:?} is reserved: use its builder method")]
    ReservedField {
        /// The reserved key.
        field: String,
    },
    /// A publish time that is not `YYYY-MM-DDTHH:MM:SS.mmmZ`.
    #[error("invalid publish time {time:?}: expected YYYY-MM-DDTHH:MM:SS.mmmZ")]
    InvalidPublishTime {
        /// The rejected time.
        time: String,
    },
    /// Binding or configuring a loopback listener failed.
    #[error("registry listener: {0}")]
    Io(#[from] std::io::Error),
}
