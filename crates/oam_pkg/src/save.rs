//! What `oam add` writes into `package.json`: npm's `saveSpec`.
//!
//! The whole of this module is one rule, taken from arborist's `reify.js`
//! (`[_saveIdealTree]`'s `updateNodes`), and the rule is subtler than it
//! looks. Quoting the source:
//!
//! ```text
//! const version = child.version
//! const prefixRange = version ? this.options.savePrefix + version : '*'
//! // if we installed a range, then we save the range specified
//! // if it is not a subset of the ^x.y.z.  eg, installing a range
//! // of `1.x <1.2.3` will not be saved as `^1.2.0`, because that
//! // would allow versions outside the requested range.  Tags and
//! // specific versions save with the save-prefix.
//! const isRange = (subSpec || req).type === 'range'
//! let range = spec
//! if (!isRange || spec === '*' || subset(prefixRange, spec, { loose: true })) {
//!   range = prefixRange
//! }
//! newSpec = alias ? `npm:${pname}@${range}` : range
//! ```
//!
//! Read literally, that gives three outcomes:
//!
//! 1. **A tag or an exact version** (`!isRange`) writes `savePrefix +
//!    version`, so `oam add foo@1.2.3` writes `^1.2.3`, NOT `1.2.3`. That
//!    surprises people, and it is npm's behaviour: with the default
//!    `save-prefix` of `^`, an exact install becomes a caret range.
//! 2. **`*`** writes the prefix too, because `spec === '*'`.
//! 3. **A range** writes the range *as given* -- unless the prefixed form is
//!    already inside it (`subset(prefixRange, spec)`), in which case the
//!    prefix is used because it cannot widen what was asked for. So
//!    `foo@^1.2.0` stays `^1.2.0` (it is a subset of itself), while
//!    `foo@1.x <1.2.3` stays as written, because `^1.2.0` would permit
//!    versions the user excluded.
//!
//! `savePrefix` is npm's `save-prefix` config, default `^`; `--save-exact`
//! flattens it to `''`, which is what produces a bare `1.2.3`. Both are
//! options here, so the default is explicit rather than assumed.
//!
//! # What is not modelled
//!
//! The git, remote-tarball and `file:`/directory branches, because this crate
//! refuses those specs before it gets here. An alias IS handled, since the
//! resolver picks the aliased package and the manifest records `npm:<real>@<range>`.

use crate::semver::{Options, Range, Version, subset};
use crate::spec::{Spec, SpecKind};

/// npm's `save-prefix` config, defaulted as npm defaults it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavePrefix(String);

impl Default for SavePrefix {
    /// `^`, npm's `save-prefix` default.
    fn default() -> SavePrefix {
        SavePrefix("^".to_owned())
    }
}

impl SavePrefix {
    /// The default prefix, `^`.
    pub fn caret() -> SavePrefix {
        SavePrefix::default()
    }

    /// `--save-exact`: the empty prefix, so a bare `1.2.3` is written.
    pub fn exact() -> SavePrefix {
        SavePrefix(String::new())
    }

    /// Any other prefix (`~`, `>=`, ...). An empty string means exact.
    pub fn new(prefix: &str) -> SavePrefix {
        SavePrefix(prefix.to_owned())
    }

    /// The prefix as configured.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why a save spec could not be computed.
#[derive(Debug, thiserror::Error)]
pub enum SaveSpecError {
    /// The spec is not one this module can write into a manifest.
    #[error("{name}@{spec}: {reason}")]
    UnsupportedSpec {
        /// The dependency name.
        name: String,
        /// The spec as written.
        spec: String,
        /// Why it cannot be saved.
        reason: String,
    },
    /// The range as written is not a range the semver module can parse.
    #[error("{name}@{spec}: not a semver range ({reason})")]
    BadRange {
        /// The dependency name.
        name: String,
        /// The spec as written.
        spec: String,
        /// The parse failure.
        reason: String,
    },
}

/// The range `oam add` should write for `name`, given the spec the user typed
/// and the version the resolver picked.
///
/// `spec` is the spec text as written (`^1.2.0`, `1.2.3`, `latest`, empty for
/// a bare name); `picked` is the version the resolver settled on. `prefix` is
/// npm's `save-prefix`.
///
/// # Errors
///
/// [`SaveSpecError::UnsupportedSpec`] for a spec this crate refuses anyway
/// (git, remote, file), and [`SaveSpecError::BadRange`] when a range that
/// parsed as a spec cannot be re-parsed as a range -- which would be a bug in
/// the spec module, reported rather than papered over.
pub fn save_spec(
    name: &str,
    spec: &str,
    picked: &Version,
    prefix: &SavePrefix,
) -> Result<String, SaveSpecError> {
    let parsed = Spec::resolve(name, spec, crate::spec::Platform::HOST).map_err(|e| {
        SaveSpecError::UnsupportedSpec {
            name: name.to_owned(),
            spec: spec.to_owned(),
            reason: e.to_string(),
        }
    })?;

    // An alias records the real package name: `"x": "npm:real@^1.2.3"`. The
    // range is computed from the INNER spec, which is what the resolver used,
    // and the alias's own `fetch_spec` is `None` by design (there is nothing
    // to ask the registry for under the outer name).
    if let SpecKind::Alias(inner) = parsed.kind() {
        let real = inner
            .name()
            .ok_or_else(|| SaveSpecError::UnsupportedSpec {
                name: name.to_owned(),
                spec: spec.to_owned(),
                reason: "an alias must name a package".to_owned(),
            })?
            .to_owned();
        if !inner.kind().is_registry() {
            return Err(SaveSpecError::UnsupportedSpec {
                name: name.to_owned(),
                spec: spec.to_owned(),
                reason: format!(
                    "an alias of a {} dependency is not supported yet",
                    inner.kind().name()
                ),
            });
        }
        let range = range_for(name, spec, inner, picked, prefix)?;
        return Ok(format!("npm:{real}@{range}"));
    }

    // Everything else must be a registry spec: this crate does not resolve a
    // git, remote-tarball or `file:` dependency, so there is nothing to save.
    if !parsed.kind().is_registry() {
        return Err(SaveSpecError::UnsupportedSpec {
            name: name.to_owned(),
            spec: spec.to_owned(),
            reason: format!(
                "{} dependencies are not supported yet",
                parsed.kind().name()
            ),
        });
    }

    range_for(name, spec, &parsed, picked, prefix)
}

/// npm's `range` computation: the raw range, or the prefixed version.
fn range_for(
    name: &str,
    spec: &str,
    parsed: &Spec,
    picked: &Version,
    prefix: &SavePrefix,
) -> Result<String, SaveSpecError> {
    // The text as written, per npa's `fetchSpec`: the trimmed raw spec for a
    // registry dep, and `*` when the user wrote nothing. `spec` is the
    // fallback for a caller that passes text the spec did not keep.
    let raw = parsed.fetch_spec().unwrap_or(spec).trim();
    let raw = if raw.is_empty() { "*" } else { raw };

    let prefix_range = format!("{}{}", prefix.as_str(), picked.normalized());

    // `!isRange`: a tag or a specific version. Both write the prefix, which is
    // what turns `oam add foo@1.2.3` into `"foo": "^1.2.3"`.
    if !matches!(parsed.kind(), SpecKind::Range(_)) {
        return Ok(prefix_range);
    }

    // `spec === '*'` writes the prefix.
    if raw == "*" {
        return Ok(prefix_range);
    }

    // A range: keep it as written, unless the prefixed form is already inside
    // it -- `subset(prefixRange, spec, { loose: true })`.
    let options = Options::LOOSE;
    let as_written = Range::parse_with(raw, options).map_err(|e| SaveSpecError::BadRange {
        name: name.to_owned(),
        spec: spec.to_owned(),
        reason: e.to_string(),
    })?;
    let prefixed =
        Range::parse_with(&prefix_range, options).map_err(|e| SaveSpecError::BadRange {
            name: name.to_owned(),
            spec: prefix_range.clone(),
            reason: e.to_string(),
        })?;
    if subset(&prefixed, &as_written) {
        Ok(prefix_range)
    } else {
        Ok(raw.to_owned())
    }
}

/// Which dependency map a save goes into, npm's `saveType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveType {
    /// `dependencies` (npm's `prod`, the default).
    Prod,
    /// `devDependencies` (`--save-dev`).
    Dev,
    /// `optionalDependencies` (`--save-optional`).
    Optional,
    /// `peerDependencies` (`--save-peer`).
    Peer,
}

impl SaveType {
    /// The dependency map this writes to.
    pub fn kind(self) -> crate::manifest::DepKind {
        match self {
            SaveType::Prod => crate::manifest::DepKind::Prod,
            SaveType::Dev => crate::manifest::DepKind::Dev,
            SaveType::Optional => crate::manifest::DepKind::Optional,
            SaveType::Peer => crate::manifest::DepKind::Peer,
        }
    }

    /// npm's name for it, as `saveTypeMap` spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            SaveType::Prod => "prod",
            SaveType::Dev => "dev",
            SaveType::Optional => "optional",
            SaveType::Peer => "peer",
        }
    }

    /// Infers the save type for `name` from where it already appears, which is
    /// npm's `inferSaveType`: the maps in npm's priority order, and `prod`
    /// when the name is not there at all.
    ///
    /// The order is `dev`, `optional`, `prod`, `peerOptional`, `peer` --
    /// npm's `saveTypeMap` key order, which is NOT the dependency load order.
    pub fn infer(manifest: &crate::manifest::Manifest, name: &str) -> SaveType {
        let kinds = manifest.kinds_of(name);
        // npm's map order, as a lookup.
        for (kind, save) in [
            (crate::manifest::DepKind::Dev, SaveType::Dev),
            (crate::manifest::DepKind::Optional, SaveType::Optional),
            (crate::manifest::DepKind::Prod, SaveType::Prod),
            (crate::manifest::DepKind::Peer, SaveType::Peer),
        ] {
            if kinds.contains(&kind) {
                return save;
            }
        }
        SaveType::Prod
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse_loose(text).expect("a version")
    }

    /// The rule that surprises people: an exact version saves as a caret
    /// range, because `!isRange` takes the prefix branch.
    #[test]
    fn an_exact_version_saves_with_the_prefix() {
        let spec = save_spec("foo", "1.2.3", &v("1.2.3"), &SavePrefix::caret()).unwrap();
        assert_eq!(spec, "^1.2.3", "npm writes ^1.2.3 for `npm i foo@1.2.3`");
    }

    /// `--save-exact` is the empty prefix, which is what produces a bare
    /// version.
    #[test]
    fn save_exact_writes_a_bare_version() {
        let spec = save_spec("foo", "1.2.3", &v("1.2.3"), &SavePrefix::exact()).unwrap();
        assert_eq!(spec, "1.2.3");
    }

    /// A caret range is NORMALLY rewritten to the resolved version: the
    /// prefixed form is a subset of what was asked for, so npm takes it. This
    /// is why `npm i lodash@^4.0.0` leaves `"^4.17.21"` in package.json -- the
    /// most surprising consequence of the `subset` term, and the reason the
    /// tests below exist.
    #[test]
    fn a_caret_range_is_rewritten_to_the_resolved_version() {
        let spec = save_spec("foo", "^1.2.0", &v("1.2.5"), &SavePrefix::caret()).unwrap();
        assert_eq!(
            spec, "^1.2.5",
            "the prefix wins when it is inside the range"
        );
    }

    /// A range the prefix would WIDEN is kept as written. `1.x <1.2.3` does
    /// not contain `^1.2.0`, because `^1.2.0` allows 1.3.0 and the user
    /// excluded it. This is npm's own example, from the comment in reify.js.
    #[test]
    fn a_range_the_prefix_would_widen_is_kept_as_written() {
        let spec = save_spec("foo", "1.x <1.2.3", &v("1.2.0"), &SavePrefix::caret()).unwrap();
        assert_eq!(spec, "1.x <1.2.3");
    }

    /// A tilde range is KEPT: the prefixed form (`^1.2.5`, which allows
    /// 1.5.0) is not inside `~1.2.0` (which allows only 1.2.x), so replacing
    /// it would widen what the user asked for. npm writes `~1.2.0`.
    #[test]
    fn a_tilde_range_is_kept_as_written() {
        let spec = save_spec("foo", "~1.2.0", &v("1.2.5"), &SavePrefix::caret()).unwrap();
        assert_eq!(spec, "~1.2.0", "the prefix would widen a tilde range");
    }

    /// `=1.2.0` is NOT a range to npm: npa runs `semver.valid(spec, true)`
    /// first, and the loose grammar accepts a leading `=` (and `v`), so the
    /// spec types as `version` and takes the `!isRange` prefix branch, exactly
    /// like `1.2.3`. `npa('foo@=1.2.0').type` is `'version'`, so
    /// `npm i foo@=1.2.0` writes `^1.2.0`; a bare pin needs `--save-exact`.
    #[test]
    fn an_equals_pinned_version_saves_like_an_exact_version() {
        let spec = save_spec("foo", "=1.2.0", &v("1.2.0"), &SavePrefix::caret()).unwrap();
        assert_eq!(spec, "^1.2.0", "npa types `=1.2.0` as a version");
        let spec = save_spec("foo", "v1.2.0", &v("1.2.0"), &SavePrefix::caret()).unwrap();
        assert_eq!(spec, "^1.2.0", "npa types `v1.2.0` as a version");
        let spec = save_spec("foo", "=1.2.0", &v("1.2.0"), &SavePrefix::exact()).unwrap();
        assert_eq!(spec, "1.2.0", "--save-exact writes the bare version");
    }

    /// `*` writes the prefix: the user asked for anything, and npm records
    /// what it actually installed.
    #[test]
    fn a_star_spec_writes_the_prefix() {
        let spec = save_spec("foo", "*", &v("2.0.0"), &SavePrefix::caret()).unwrap();
        assert_eq!(spec, "^2.0.0");
        // And an empty spec is the same thing (`npa` reads it as `*`).
        let spec = save_spec("foo", "", &v("2.0.0"), &SavePrefix::caret()).unwrap();
        assert_eq!(spec, "^2.0.0");
    }

    /// A tag writes the prefix, because `!isRange` covers tags too.
    #[test]
    fn a_tag_writes_the_prefix() {
        let spec = save_spec("foo", "latest", &v("3.1.4"), &SavePrefix::caret()).unwrap();
        assert_eq!(spec, "^3.1.4");
        let spec = save_spec("foo", "next", &v("4.0.0-rc.1"), &SavePrefix::caret()).unwrap();
        assert_eq!(spec, "^4.0.0-rc.1");
    }

    /// A tilde prefix is used as configured.
    #[test]
    fn a_configured_prefix_is_used() {
        let spec = save_spec("foo", "1.2.3", &v("1.2.3"), &SavePrefix::new("~")).unwrap();
        assert_eq!(spec, "~1.2.3");
    }

    /// An alias saves the real name and the inner range, with the same
    /// prefix/subset rule applied to the inner spec.
    #[test]
    fn an_alias_saves_the_real_name() {
        // `^1.0.0` with 1.4.0 resolved: the prefix is inside, so it is taken.
        let spec = save_spec("x", "npm:other@^1.0.0", &v("1.4.0"), &SavePrefix::caret()).unwrap();
        assert_eq!(spec, "npm:other@^1.4.0");

        // An alias of an exact version takes the prefix too.
        let spec = save_spec("x", "npm:other@1.2.3", &v("1.2.3"), &SavePrefix::caret()).unwrap();
        assert_eq!(spec, "npm:other@^1.2.3");
    }

    /// A spec this crate refuses is refused here too, by name.
    #[test]
    fn an_unsupported_spec_is_refused_by_name() {
        for spec in [
            "git+https://example.test/a.git",
            "https://example.test/a.tgz",
            "file:../a",
        ] {
            match save_spec("a", spec, &v("1.0.0"), &SavePrefix::caret()) {
                Err(SaveSpecError::UnsupportedSpec { name, reason, .. }) => {
                    assert_eq!(name, "a");
                    assert!(!reason.is_empty());
                }
                other => panic!("{spec:?} must be refused, got {other:?}"),
            }
        }
    }

    /// `inferSaveType`: the map a name is already in decides, in npm's map
    /// order (dev, optional, prod, peer), and `prod` when it is nowhere.
    #[test]
    fn the_save_type_is_inferred_from_where_the_name_already_is() {
        let mut manifest = crate::manifest::Manifest::parse(
            br#"{
              "name": "x",
              "dependencies": { "prod-dep": "^1.0.0" },
              "devDependencies": { "dev-dep": "^1.0.0" },
              "optionalDependencies": { "opt-dep": "^1.0.0" },
              "peerDependencies": { "peer-dep": "^1.0.0" }
            }"#,
        )
        .unwrap();

        assert_eq!(SaveType::infer(&manifest, "prod-dep"), SaveType::Prod);
        assert_eq!(SaveType::infer(&manifest, "dev-dep"), SaveType::Dev);
        assert_eq!(SaveType::infer(&manifest, "opt-dep"), SaveType::Optional);
        assert_eq!(SaveType::infer(&manifest, "peer-dep"), SaveType::Peer);
        // Nowhere: prod, the default.
        assert_eq!(SaveType::infer(&manifest, "brand-new"), SaveType::Prod);

        // A name in BOTH dev and prod infers dev, because dev comes first in
        // npm's map order -- not the load order, which would say prod.
        manifest
            .set_dep(crate::manifest::DepKind::Dev, "both", "^1.0.0")
            .unwrap();
        manifest
            .set_dep(crate::manifest::DepKind::Prod, "both", "^1.0.0")
            .unwrap();
        assert_eq!(
            SaveType::infer(&manifest, "both"),
            SaveType::Dev,
            "npm's map order puts dev before prod"
        );
    }

    /// Each save type names its dependency map.
    #[test]
    fn save_types_map_to_dependency_maps() {
        use crate::manifest::DepKind;
        assert_eq!(SaveType::Prod.kind(), DepKind::Prod);
        assert_eq!(SaveType::Dev.kind(), DepKind::Dev);
        assert_eq!(SaveType::Optional.kind(), DepKind::Optional);
        assert_eq!(SaveType::Peer.kind(), DepKind::Peer);
        assert_eq!(SaveType::Prod.as_str(), "prod");
        assert_eq!(SaveType::Dev.as_str(), "dev");
        assert_eq!(SaveType::Optional.as_str(), "optional");
        assert_eq!(SaveType::Peer.as_str(), "peer");
    }
}
