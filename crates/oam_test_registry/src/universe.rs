//! The package universe: what the fake registry knows.
//!
//! A [`Universe`] is plain data -- packages, their published versions and
//! dist-tags -- with no sockets involved. Publishing a [`PackageVersion`]
//! builds its tarball and hashes it once, so everything a packument states
//! about a version (`dist.integrity`, `dist.shasum`) is derived from the very
//! bytes the server later hands out.

use std::collections::BTreeMap;
use std::sync::Arc;

use base64::Engine as _;
use serde_json::{Map, Value, json};
use sha1::Sha1;
use sha2::{Digest as _, Sha512};

use crate::error::RegistryError;
use crate::tarball;

/// Manifest keys [`PackageVersion::field`] refuses, because each has a
/// dedicated builder method or is computed by the registry.
const RESERVED_FIELDS: &[&str] = &[
    "name",
    "version",
    "license",
    "bin",
    "scripts",
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
    "peerDependenciesMeta",
    "engines",
    "os",
    "cpu",
    "libc",
    "funding",
    "deprecated",
    "hasInstallScript",
    "dist",
    "_id",
];

/// The version-object keys an abbreviated ("corgi") packument keeps. Anything
/// else -- `license`, `scripts`, `_id`, free-form fields -- appears only in
/// the full document, which is exactly why a resolver that wants a license
/// has to read it from somewhere other than the install-v1 response.
const ABBREVIATED_FIELDS: &[&str] = &[
    "name",
    "version",
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "bundleDependencies",
    "bundledDependencies",
    "peerDependencies",
    "peerDependenciesMeta",
    "bin",
    "directories",
    "engines",
    "os",
    "cpu",
    "libc",
    "funding",
    "deprecated",
    "hasInstallScript",
    "_hasShrinkwrap",
    "dist",
];

/// Lifecycle scripts whose presence makes a version "have an install script".
const INSTALL_SCRIPTS: &[&str] = &["preinstall", "install", "postinstall"];

/// Seconds since the Unix epoch of 2020-01-01T00:00:00Z, where the default
/// publish clock starts.
const DEFAULT_CLOCK_EPOCH: u64 = 1_577_836_800;
/// The default publish clock advances one hour per event.
const DEFAULT_CLOCK_STEP: u64 = 3_600;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Bin {
    /// `"bin": "./cli.js"` -- the command is named after the package.
    Path(String),
    /// `"bin": { "cmd": "./cli.js" }`.
    Commands(Map<String, Value>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileEntry {
    contents: Vec<u8>,
    executable: bool,
}

/// One version of a package, declared field by field and then handed to
/// [`Universe::publish`] (or [`crate::Registry::publish`] on a live server).
///
/// The builder itself never fails; everything is validated at publish time so
/// a declaration reads as one uninterrupted chain.
///
/// ```
/// use oam_test_registry::{PackageVersion, Universe};
///
/// let mut universe = Universe::new();
/// universe
///     .publish(
///         "@acme/cli",
///         PackageVersion::new("1.2.0")
///             .dependency("left-pad", "^1.3.0")
///             .bin("acme", "bin/acme.js")
///             .executable("bin/acme.js", "#!/usr/bin/env node\n"),
///     )
///     .unwrap();
/// assert!(universe.integrity("@acme/cli", "1.2.0").unwrap().starts_with("sha512-"));
/// ```
#[derive(Debug, Clone)]
pub struct PackageVersion {
    version: String,
    dependencies: Map<String, Value>,
    dev_dependencies: Map<String, Value>,
    optional_dependencies: Map<String, Value>,
    peer_dependencies: Map<String, Value>,
    peer_dependencies_meta: Map<String, Value>,
    bin: Option<Bin>,
    scripts: Map<String, Value>,
    engines: Map<String, Value>,
    os: Vec<String>,
    cpu: Vec<String>,
    libc: Vec<String>,
    deprecated: Option<String>,
    has_install_script: bool,
    license: Option<String>,
    funding: Option<Value>,
    extra: Map<String, Value>,
    files: BTreeMap<String, FileEntry>,
    published_at: Option<String>,
    tag: Option<String>,
}

impl PackageVersion {
    /// Start declaring the version `version` (a plain semantic version such
    /// as `1.2.3` or `2.0.0-beta.1`; build metadata is refused at publish).
    pub fn new(version: impl Into<String>) -> Self {
        Self {
            version: version.into(),
            dependencies: Map::new(),
            dev_dependencies: Map::new(),
            optional_dependencies: Map::new(),
            peer_dependencies: Map::new(),
            peer_dependencies_meta: Map::new(),
            bin: None,
            scripts: Map::new(),
            engines: Map::new(),
            os: Vec::new(),
            cpu: Vec::new(),
            libc: Vec::new(),
            deprecated: None,
            has_install_script: false,
            license: None,
            funding: None,
            extra: Map::new(),
            files: BTreeMap::new(),
            published_at: None,
            tag: None,
        }
    }

    /// Add an entry to `dependencies`. The range is stored verbatim: the
    /// registry never interprets it, so any spec a test wants to exercise
    /// (ranges, tags, `npm:` aliases, URLs) can be declared.
    pub fn dependency(mut self, name: impl Into<String>, range: impl Into<String>) -> Self {
        self.dependencies
            .insert(name.into(), Value::String(range.into()));
        self
    }

    /// Add an entry to `devDependencies`.
    pub fn dev_dependency(mut self, name: impl Into<String>, range: impl Into<String>) -> Self {
        self.dev_dependencies
            .insert(name.into(), Value::String(range.into()));
        self
    }

    /// Add an entry to `optionalDependencies`.
    ///
    /// It is *not* mirrored into `dependencies`. Some published packages
    /// carry that duplication (older npm clients normalized manifests that
    /// way) and some do not; a test that needs the duplicated shape declares
    /// the dependency under both.
    pub fn optional_dependency(
        mut self,
        name: impl Into<String>,
        range: impl Into<String>,
    ) -> Self {
        self.optional_dependencies
            .insert(name.into(), Value::String(range.into()));
        self
    }

    /// Add an entry to `peerDependencies`.
    pub fn peer_dependency(mut self, name: impl Into<String>, range: impl Into<String>) -> Self {
        self.peer_dependencies
            .insert(name.into(), Value::String(range.into()));
        self
    }

    /// Mark the peer `name` optional: `peerDependenciesMeta[name] =
    /// {"optional": true}`. As on the real registry this is independent of
    /// `peerDependencies` -- a package may declare meta for a peer it does
    /// not list.
    pub fn optional_peer(self, name: impl Into<String>) -> Self {
        self.peer_dependency_meta(name, json!({ "optional": true }))
    }

    /// Set `peerDependenciesMeta[name]` to an arbitrary value, for tests that
    /// need a shape other than `{"optional": true}`.
    pub fn peer_dependency_meta(mut self, name: impl Into<String>, meta: Value) -> Self {
        self.peer_dependencies_meta.insert(name.into(), meta);
        self
    }

    /// Add `command` to the object form of `bin`. Replaces a string-form
    /// `bin` set earlier with [`bin_path`](Self::bin_path).
    pub fn bin(mut self, command: impl Into<String>, path: impl Into<String>) -> Self {
        let mut commands = match self.bin.take() {
            Some(Bin::Commands(commands)) => commands,
            Some(Bin::Path(_)) | None => Map::new(),
        };
        commands.insert(command.into(), Value::String(path.into()));
        self.bin = Some(Bin::Commands(commands));
        self
    }

    /// Set the string form of `bin` (`"bin": "./cli.js"`), where the command
    /// takes the package's name. Replaces any object-form entries.
    pub fn bin_path(mut self, path: impl Into<String>) -> Self {
        self.bin = Some(Bin::Path(path.into()));
        self
    }

    /// Add an entry to `scripts`. A `preinstall`, `install` or `postinstall`
    /// script makes the packument state `hasInstallScript: true`, as the
    /// real registry computes it.
    pub fn script(mut self, name: impl Into<String>, command: impl Into<String>) -> Self {
        self.scripts
            .insert(name.into(), Value::String(command.into()));
        self
    }

    /// Add an entry to `engines` (for example `engine("node", ">=18")`).
    pub fn engine(mut self, name: impl Into<String>, range: impl Into<String>) -> Self {
        self.engines
            .insert(name.into(), Value::String(range.into()));
        self
    }

    /// Set the `os` list (for example `["linux", "!win32"]`).
    pub fn os<I, S>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.os = values.into_iter().map(Into::into).collect();
        self
    }

    /// Set the `cpu` list (for example `["x64", "arm64"]`).
    pub fn cpu<I, S>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.cpu = values.into_iter().map(Into::into).collect();
        self
    }

    /// Set the `libc` list (for example `["glibc"]` or `["musl"]`).
    pub fn libc<I, S>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.libc = values.into_iter().map(Into::into).collect();
        self
    }

    /// Publish the version already deprecated, with this message. The field
    /// lives in the packument only, never in the tarball's `package.json`.
    pub fn deprecated(mut self, message: impl Into<String>) -> Self {
        self.deprecated = Some(message.into());
        self
    }

    /// Force `hasInstallScript: true` in the packument without declaring a
    /// script -- the shape of a package whose install step is implied by a
    /// `binding.gyp`. Passing `false` restores the default, where the flag
    /// follows the declared [`script`](Self::script)s.
    pub fn has_install_script(mut self, yes: bool) -> Self {
        self.has_install_script = yes;
        self
    }

    /// Set `license` (an SPDX expression, stored verbatim).
    pub fn license(mut self, license: impl Into<String>) -> Self {
        self.license = Some(license.into());
        self
    }

    /// Set `funding` to any of the shapes npm accepts: a URL string, a
    /// `{type, url}` object, or an array of either.
    pub fn funding(mut self, funding: Value) -> Self {
        self.funding = Some(funding);
        self
    }

    /// Set a manifest field that has no dedicated method (`main`, `exports`,
    /// `bundleDependencies`, `type`, ...). It appears in the tarball's
    /// `package.json` and in the full packument; the abbreviated packument
    /// keeps it only if the install-v1 format carries that key. A key that
    /// does have a dedicated method is refused at publish with
    /// [`RegistryError::ReservedField`].
    pub fn field(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extra.insert(key.into(), value);
        self
    }

    /// Add a file to the tarball at `path` (relative to the package root,
    /// forward slashes), mode `0644`. Declaring the same path again replaces
    /// the earlier contents. `package.json` is generated and cannot be
    /// supplied.
    pub fn file(mut self, path: impl Into<String>, contents: impl Into<Vec<u8>>) -> Self {
        self.files.insert(
            path.into(),
            FileEntry {
                contents: contents.into(),
                executable: false,
            },
        );
        self
    }

    /// Like [`file`](Self::file) but mode `0755`, for `bin` targets.
    pub fn executable(mut self, path: impl Into<String>, contents: impl Into<Vec<u8>>) -> Self {
        self.files.insert(
            path.into(),
            FileEntry {
                contents: contents.into(),
                executable: true,
            },
        );
        self
    }

    /// Set the publish time recorded in the packument's `time` map, as
    /// `YYYY-MM-DDTHH:MM:SS.mmmZ`. Without it the universe assigns times
    /// from a fixed clock that starts at 2020-01-01 and advances one hour per
    /// publish, so declaration order is also chronological order. The time
    /// never reaches the tarball: integrity does not depend on it.
    pub fn published_at(mut self, time: impl Into<String>) -> Self {
        self.published_at = Some(time.into());
        self
    }

    /// Publish under the dist-tag `tag` instead of `latest`, as `npm publish
    /// --tag` does. Without it every publish moves `latest` to the new
    /// version.
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tag = Some(tag.into());
        self
    }

    /// The `package.json` object of this version for package `name`, keys in
    /// a fixed order so the serialized bytes are stable.
    fn manifest(&self, name: &str) -> Map<String, Value> {
        fn object(manifest: &mut Map<String, Value>, key: &str, map: &Map<String, Value>) {
            if !map.is_empty() {
                manifest.insert(key.to_owned(), Value::Object(map.clone()));
            }
        }
        fn list(manifest: &mut Map<String, Value>, key: &str, values: &[String]) {
            if !values.is_empty() {
                manifest.insert(key.to_owned(), json!(values));
            }
        }

        let mut manifest = Map::new();
        manifest.insert("name".to_owned(), json!(name));
        manifest.insert("version".to_owned(), json!(self.version));
        if let Some(license) = &self.license {
            manifest.insert("license".to_owned(), json!(license));
        }
        match &self.bin {
            Some(Bin::Path(path)) => {
                manifest.insert("bin".to_owned(), json!(path));
            }
            Some(Bin::Commands(commands)) => {
                manifest.insert("bin".to_owned(), Value::Object(commands.clone()));
            }
            None => {}
        }
        object(&mut manifest, "scripts", &self.scripts);
        object(&mut manifest, "dependencies", &self.dependencies);
        object(&mut manifest, "devDependencies", &self.dev_dependencies);
        object(
            &mut manifest,
            "optionalDependencies",
            &self.optional_dependencies,
        );
        object(&mut manifest, "peerDependencies", &self.peer_dependencies);
        object(
            &mut manifest,
            "peerDependenciesMeta",
            &self.peer_dependencies_meta,
        );
        object(&mut manifest, "engines", &self.engines);
        list(&mut manifest, "os", &self.os);
        list(&mut manifest, "cpu", &self.cpu);
        list(&mut manifest, "libc", &self.libc);
        if let Some(funding) = &self.funding {
            manifest.insert("funding".to_owned(), funding.clone());
        }
        for (key, value) in &self.extra {
            manifest.insert(key.clone(), value.clone());
        }
        manifest
    }
}

/// A version as stored after publishing: the manifest, the registry-side
/// metadata, and the tarball with its digests.
#[derive(Debug, Clone)]
struct Published {
    version: String,
    manifest: Map<String, Value>,
    deprecated: Option<String>,
    has_install_script: bool,
    time: String,
    tarball: Arc<Vec<u8>>,
    integrity: String,
    shasum: String,
    file_count: usize,
    unpacked_size: usize,
}

#[derive(Debug, Clone, Default)]
struct Package {
    /// In publish order, which is the order `versions` has in a packument.
    versions: Vec<Published>,
    dist_tags: BTreeMap<String, String>,
    created: String,
    modified: String,
}

impl Package {
    fn version(&self, version: &str) -> Option<&Published> {
        self.versions.iter().find(|v| v.version == version)
    }

    /// Move `modified` forward to `time`; it never goes backwards, so a
    /// version published with an old explicit time does not rewind it.
    fn touch(&mut self, time: &str) {
        if time > self.modified.as_str() {
            self.modified = time.to_owned();
        }
    }
}

/// A set of packages, their versions and dist-tags.
///
/// Build one, then serve it with [`crate::Registry::start`]. Two universes
/// built by the same sequence of calls are byte-identical in every tarball
/// and digest, on every platform.
#[derive(Debug, Clone, Default)]
pub struct Universe {
    packages: BTreeMap<String, Package>,
    /// Events the default clock has timed so far.
    ticks: u64,
}

impl Universe {
    /// An empty universe.
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish `version` of package `name` (`left-pad` or `@scope/name`),
    /// creating the package on its first version.
    ///
    /// The tarball is built and hashed here. `latest` moves to the new
    /// version unless it was declared with [`PackageVersion::tag`], in which
    /// case only that tag moves; a package whose every version was published
    /// under another tag therefore has no `latest`, exactly as on npm.
    pub fn publish(
        &mut self,
        name: &str,
        version: PackageVersion,
    ) -> Result<&mut Self, RegistryError> {
        validate_name(name)?;
        validate_version(&version.version)?;
        if let Some(tag) = &version.tag {
            validate_tag(tag)?;
        }
        if let Some(time) = &version.published_at {
            validate_time(time)?;
        }
        if let Some(field) = version
            .extra
            .keys()
            .find(|key| RESERVED_FIELDS.contains(&key.as_str()))
        {
            return Err(RegistryError::ReservedField {
                field: field.clone(),
            });
        }
        for path in version.files.keys() {
            validate_file_path(path)?;
        }
        if self
            .packages
            .get(name)
            .is_some_and(|package| package.version(&version.version).is_some())
        {
            return Err(RegistryError::DuplicateVersion {
                name: name.to_owned(),
                version: version.version,
            });
        }

        let manifest = version.manifest(name);
        let mut package_json =
            serde_json::to_vec_pretty(&manifest).expect("a JSON object always serializes");
        package_json.push(b'\n');

        // package.json first, then the declared files in path order (the
        // BTreeMap's), each under the `package/` root npm tarballs use.
        let paths: Vec<String> = version
            .files
            .keys()
            .map(|path| format!("package/{path}"))
            .collect();
        let mut entries = vec![tarball::Entry {
            path: "package/package.json",
            mode: 0o644,
            data: &package_json,
        }];
        for (path, file) in paths.iter().zip(version.files.values()) {
            entries.push(tarball::Entry {
                path,
                mode: if file.executable { 0o755 } else { 0o644 },
                data: &file.contents,
            });
        }
        let bytes =
            tarball::build(&entries).map_err(|(path, reason)| RegistryError::InvalidFilePath {
                path: path.trim_start_matches("package/").to_owned(),
                reason,
            })?;

        let integrity = format!(
            "sha512-{}",
            base64::engine::general_purpose::STANDARD.encode(Sha512::digest(&bytes))
        );
        let shasum: String = Sha1::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let unpacked_size = package_json.len()
            + version
                .files
                .values()
                .map(|f| f.contents.len())
                .sum::<usize>();
        let has_install_script = version.has_install_script
            || INSTALL_SCRIPTS
                .iter()
                .any(|script| version.scripts.contains_key(*script));

        let time = match version.published_at {
            Some(time) => time,
            None => self.next_default_time(),
        };
        let package = self.packages.entry(name.to_owned()).or_default();
        if package.versions.is_empty() {
            package.created = time.clone();
        }
        package.touch(&time);
        package.dist_tags.insert(
            version.tag.unwrap_or_else(|| "latest".to_owned()),
            version.version.clone(),
        );
        package.versions.push(Published {
            version: version.version,
            manifest,
            deprecated: version.deprecated,
            has_install_script,
            time,
            tarball: Arc::new(bytes),
            integrity,
            shasum,
            file_count: entries.len(),
            unpacked_size,
        });
        Ok(self)
    }

    /// Point the dist-tag `tag` of package `name` at the published version
    /// `version`, creating the tag or moving it. The package's `modified`
    /// time advances, so a packument's ETag changes with the move.
    pub fn set_dist_tag(
        &mut self,
        name: &str,
        tag: &str,
        version: &str,
    ) -> Result<&mut Self, RegistryError> {
        validate_tag(tag)?;
        self.published(name, version)?;
        let time = self.next_default_time();
        let package = self.packages.get_mut(name).expect("checked just above");
        package.dist_tags.insert(tag.to_owned(), version.to_owned());
        package.touch(&time);
        Ok(self)
    }

    /// Delete the dist-tag `tag` of package `name`. Removing a tag the
    /// package does not have is an [`RegistryError::InvalidDistTag`] error
    /// rather than a no-op, so a typo in a test does not pass silently.
    pub fn remove_dist_tag(&mut self, name: &str, tag: &str) -> Result<&mut Self, RegistryError> {
        if !self.packages.contains_key(name) {
            return Err(RegistryError::UnknownPackage {
                name: name.to_owned(),
            });
        }
        let time = self.next_default_time();
        let package = self.packages.get_mut(name).expect("checked just above");
        if package.dist_tags.remove(tag).is_none() {
            return Err(RegistryError::InvalidDistTag {
                tag: tag.to_owned(),
                reason: "the package has no such tag",
            });
        }
        package.touch(&time);
        Ok(self)
    }

    /// Deprecate a published version with `message`, or lift the deprecation
    /// with `None`. Only the packument changes; the tarball and its
    /// integrity are untouched.
    pub fn deprecate(
        &mut self,
        name: &str,
        version: &str,
        message: Option<&str>,
    ) -> Result<&mut Self, RegistryError> {
        self.published(name, version)?;
        let time = self.next_default_time();
        let package = self.packages.get_mut(name).expect("checked just above");
        let published = package
            .versions
            .iter_mut()
            .find(|v| v.version == version)
            .expect("checked just above");
        published.deprecated = message.map(str::to_owned);
        package.touch(&time);
        Ok(self)
    }

    /// Whether package `name` has at least one published version.
    pub fn contains(&self, name: &str) -> bool {
        self.packages.contains_key(name)
    }

    /// The versions of `name` in publish order, or `None` for an unknown
    /// package.
    pub fn versions(&self, name: &str) -> Option<Vec<&str>> {
        let package = self.packages.get(name)?;
        Some(
            package
                .versions
                .iter()
                .map(|v| v.version.as_str())
                .collect(),
        )
    }

    /// The version the dist-tag `tag` of `name` points at.
    pub fn dist_tag(&self, name: &str, tag: &str) -> Option<&str> {
        self.packages
            .get(name)?
            .dist_tags
            .get(tag)
            .map(String::as_str)
    }

    /// The `sha512-<base64>` SRI string of the tarball of `name@version`:
    /// the value a lockfile's `integrity` must hold.
    pub fn integrity(&self, name: &str, version: &str) -> Option<&str> {
        Some(
            self.packages
                .get(name)?
                .version(version)?
                .integrity
                .as_str(),
        )
    }

    /// The lowercase hex SHA-1 of the tarball of `name@version`.
    pub fn shasum(&self, name: &str, version: &str) -> Option<&str> {
        Some(self.packages.get(name)?.version(version)?.shasum.as_str())
    }

    /// The exact `.tgz` bytes of `name@version`.
    pub fn tarball(&self, name: &str, version: &str) -> Option<&[u8]> {
        Some(
            self.packages
                .get(name)?
                .version(version)?
                .tarball
                .as_slice(),
        )
    }

    /// The tarball of `name@version` as the shared buffer the server writes
    /// from, with its SHA-1 for the ETag.
    pub(crate) fn tarball_shared(
        &self,
        name: &str,
        version: &str,
    ) -> Result<(Arc<Vec<u8>>, &str), Missing> {
        let package = self.packages.get(name).ok_or(Missing::Package)?;
        let published = package.version(version).ok_or(Missing::Version)?;
        Ok((published.tarball.clone(), published.shasum.as_str()))
    }

    /// The packument of `name` with tarball URLs rooted at `base_url`
    /// (`http://127.0.0.1:PORT`, no trailing slash): the full document, or
    /// the abbreviated install-v1 one.
    pub(crate) fn packument(&self, name: &str, base_url: &str, abbreviated: bool) -> Option<Value> {
        let package = self.packages.get(name)?;
        let mut versions = Map::new();
        for published in &package.versions {
            let mut doc = version_document(name, published, base_url);
            if abbreviated {
                doc.retain(|key, _| ABBREVIATED_FIELDS.contains(&key.as_str()));
            }
            versions.insert(published.version.clone(), Value::Object(doc));
        }

        let mut doc = Map::new();
        if !abbreviated {
            doc.insert("_id".to_owned(), json!(name));
        }
        doc.insert("name".to_owned(), json!(name));
        doc.insert("dist-tags".to_owned(), json!(package.dist_tags));
        if abbreviated {
            doc.insert("modified".to_owned(), json!(package.modified));
        }
        doc.insert("versions".to_owned(), Value::Object(versions));
        if !abbreviated {
            let mut time = Map::new();
            time.insert("created".to_owned(), json!(package.created));
            time.insert("modified".to_owned(), json!(package.modified));
            for published in &package.versions {
                time.insert(published.version.clone(), json!(published.time));
            }
            doc.insert("time".to_owned(), Value::Object(time));
        }
        Some(Value::Object(doc))
    }

    /// The full version document `GET /<name>/<spec>` returns, where `spec`
    /// is an exact version or a dist-tag.
    pub(crate) fn version_manifest(
        &self,
        name: &str,
        spec: &str,
        base_url: &str,
    ) -> Result<Value, Missing> {
        let package = self.packages.get(name).ok_or(Missing::Package)?;
        let version = package.dist_tags.get(spec).map_or(spec, String::as_str);
        let published = package.version(version).ok_or(Missing::Version)?;
        Ok(Value::Object(version_document(name, published, base_url)))
    }

    fn published(&self, name: &str, version: &str) -> Result<&Published, RegistryError> {
        let package = self
            .packages
            .get(name)
            .ok_or_else(|| RegistryError::UnknownPackage {
                name: name.to_owned(),
            })?;
        package
            .version(version)
            .ok_or_else(|| RegistryError::UnknownVersion {
                name: name.to_owned(),
                version: version.to_owned(),
            })
    }

    fn next_default_time(&mut self) -> String {
        let time = iso_time(DEFAULT_CLOCK_EPOCH + self.ticks * DEFAULT_CLOCK_STEP);
        self.ticks += 1;
        time
    }
}

/// Why a lookup found nothing; the two cases get different 404 bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Missing {
    Package,
    Version,
}

/// The path of the tarball of `name@version` on the registry, in the layout
/// the public registry uses: `/<name>/-/<unscoped name>-<version>.tgz`.
pub(crate) fn tarball_path(name: &str, version: &str) -> String {
    let unscoped = name.rsplit('/').next().unwrap_or(name);
    format!("/{name}/-/{unscoped}-{version}.tgz")
}

/// The full version object of a packument: the manifest plus the fields the
/// registry adds.
fn version_document(name: &str, published: &Published, base_url: &str) -> Map<String, Value> {
    let mut doc = published.manifest.clone();
    doc.insert(
        "_id".to_owned(),
        json!(format!("{name}@{}", published.version)),
    );
    if let Some(message) = &published.deprecated {
        doc.insert("deprecated".to_owned(), json!(message));
    }
    if published.has_install_script {
        doc.insert("hasInstallScript".to_owned(), json!(true));
    }
    doc.insert(
        "dist".to_owned(),
        json!({
            "integrity": published.integrity,
            "shasum": published.shasum,
            "tarball": format!("{base_url}{}", tarball_path(name, &published.version)),
            "fileCount": published.file_count,
            "unpackedSize": published.unpacked_size,
        }),
    );
    doc
}

fn validate_name(name: &str) -> Result<(), RegistryError> {
    let invalid = |reason| {
        Err(RegistryError::InvalidPackageName {
            name: name.to_owned(),
            reason,
        })
    };
    if name.is_empty() {
        return invalid("empty");
    }
    if name.len() > 214 {
        return invalid("longer than 214 bytes");
    }
    let parts: Vec<&str> = match name.strip_prefix('@') {
        Some(scoped) => match scoped.split_once('/') {
            Some((scope, bare)) => vec![scope, bare],
            None => return invalid("a scoped name needs the form @scope/name"),
        },
        None => vec![name],
    };
    for part in parts {
        if part.is_empty() {
            return invalid("the scope and the name must both be non-empty");
        }
        if part.starts_with('.') || part.starts_with('_') {
            return invalid("a scope or name must not start with '.' or '_'");
        }
        if !part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
        {
            return invalid(
                "only ASCII letters, digits, '-', '.', '_' and '~' are allowed (one '/' after a scope)",
            );
        }
    }
    Ok(())
}

/// Whether `text` is `MAJOR.MINOR.PATCH` with an optional `-prerelease`.
fn version_problem(text: &str) -> Option<&'static str> {
    if text.contains('+') {
        return Some("build metadata is not supported (registries strip it)");
    }
    let (core, prerelease) = match text.split_once('-') {
        Some((core, prerelease)) => (core, Some(prerelease)),
        None => (text, None),
    };
    let numbers: Vec<&str> = core.split('.').collect();
    if numbers.len() != 3 {
        return Some("expected MAJOR.MINOR.PATCH");
    }
    for number in numbers {
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return Some("MAJOR, MINOR and PATCH must be decimal numbers");
        }
        if number.len() > 1 && number.starts_with('0') {
            return Some("numeric components must not have leading zeros");
        }
    }
    if let Some(prerelease) = prerelease {
        for identifier in prerelease.split('.') {
            if identifier.is_empty() {
                return Some("empty prerelease identifier");
            }
            if !identifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Some("prerelease identifiers may hold only ASCII letters, digits and '-'");
            }
        }
    }
    None
}

fn validate_version(version: &str) -> Result<(), RegistryError> {
    match version_problem(version) {
        Some(reason) => Err(RegistryError::InvalidVersion {
            version: version.to_owned(),
            reason,
        }),
        None => Ok(()),
    }
}

fn validate_tag(tag: &str) -> Result<(), RegistryError> {
    let invalid = |reason| {
        Err(RegistryError::InvalidDistTag {
            tag: tag.to_owned(),
            reason,
        })
    };
    if tag.is_empty() {
        return invalid("empty");
    }
    if !tag
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    {
        return invalid("only ASCII letters, digits, '-', '.' and '_' are allowed");
    }
    // npm refuses tags that read as versions: `/<name>/<spec>` could not
    // tell the two apart.
    if version_problem(tag).is_none() {
        return invalid("a tag must not itself be a version");
    }
    Ok(())
}

fn validate_file_path(path: &str) -> Result<(), RegistryError> {
    let invalid = |reason| {
        Err(RegistryError::InvalidFilePath {
            path: path.to_owned(),
            reason,
        })
    };
    if path.is_empty() {
        return invalid("empty");
    }
    if path == "package.json" {
        return invalid("package.json is generated from the declared fields");
    }
    if path.contains('\\') {
        return invalid("use forward slashes");
    }
    if path.contains('\0') {
        return invalid("contains a NUL byte");
    }
    if path.starts_with('/') {
        return invalid("must be relative to the package root");
    }
    if path
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return invalid("must not contain empty, '.' or '..' segments");
    }
    Ok(())
}

fn validate_time(time: &str) -> Result<(), RegistryError> {
    // YYYY-MM-DDTHH:MM:SS.mmmZ, the one shape the registry emits. Fixed
    // width is also what lets `modified` be compared as a string.
    const SHAPE: &[u8] = b"dddd-dd-ddTdd:dd:dd.dddZ";
    let bytes = time.as_bytes();
    let well_formed = bytes.len() == SHAPE.len()
        && bytes.iter().zip(SHAPE).all(|(&byte, &shape)| match shape {
            b'd' => byte.is_ascii_digit(),
            literal => byte == literal,
        });
    if well_formed {
        Ok(())
    } else {
        Err(RegistryError::InvalidPublishTime {
            time: time.to_owned(),
        })
    }
}

/// Format seconds since the Unix epoch as `YYYY-MM-DDTHH:MM:SS.000Z`.
fn iso_time(epoch_seconds: u64) -> String {
    // Days to a proleptic Gregorian date (Howard Hinnant's civil_from_days),
    // restricted to dates at or after the epoch so everything is unsigned.
    let days = epoch_seconds / 86_400 + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);

    let second_of_day = epoch_seconds % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000Z",
        second_of_day / 3_600,
        second_of_day % 3_600 / 60,
        second_of_day % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_time_matches_known_instants() {
        assert_eq!(iso_time(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_time(DEFAULT_CLOCK_EPOCH), "2020-01-01T00:00:00.000Z");
        // Leap day, and the last second before a year boundary.
        assert_eq!(iso_time(1_582_934_400), "2020-02-29T00:00:00.000Z");
        assert_eq!(iso_time(1_609_459_199), "2020-12-31T23:59:59.000Z");
        assert_eq!(iso_time(tarball::ENTRY_MTIME), "1985-10-26T08:15:00.000Z");
    }

    #[test]
    fn version_shapes() {
        for good in ["0.0.0", "1.2.3", "10.20.30", "1.0.0-beta.1", "1.0.0-rc-1.x"] {
            assert_eq!(version_problem(good), None, "{good}");
        }
        for bad in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.2.x",
            "v1.2.3",
            "1.2.3-",
            "1.2.3-a..b",
            "1.2.3+build",
            "1.2.3-a_b",
        ] {
            assert!(version_problem(bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn tarball_paths_drop_the_scope_from_the_file_name() {
        assert_eq!(
            tarball_path("left-pad", "1.3.0"),
            "/left-pad/-/left-pad-1.3.0.tgz"
        );
        assert_eq!(
            tarball_path("@acme/cli", "2.0.0"),
            "/@acme/cli/-/cli-2.0.0.tgz"
        );
    }
}
