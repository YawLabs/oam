//! Package trust management for lifecycle scripts.
//!
//! By default, oam install does not run lifecycle scripts (postinstall,
//! preinstall, install). A package must appear in the trust list before its
//! scripts are allowed to execute.
//!
//! Two tiers are merged at install time:
//! - Global: `$XDG_CONFIG_HOME/oam/trust.json` (or `~/.config/oam/trust.json`)
//! - Project-local: `.oam/trust.json` at the repo root (committed, team-shared)
//!
//! `OAM_TRUST_FILE=<absolute path>` replaces BOTH tiers for the trust check
//! [`TrustConfig::load`] performs (the files are then read from that one JSON
//! file, same schema, and nothing is written). An empty or relative value is
//! ignored, as `XDG_CONFIG_HOME` is. `oam trust add` / `remove` / `list` keep
//! reading and writing the default files.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Appended to every `OAM-PKG0007` diagnostic when strict lifecycle-script
/// mode (`--strict-scripts` / `OAM_STRICT_SCRIPTS=1`) is on: the skip is then
/// an error that fails the install, and the message has to say why.
pub(crate) const STRICT_SCRIPTS_NOTE: &str = " (strict mode is on: --strict-scripts / OAM_STRICT_SCRIPTS=1 fails the install when a lifecycle script is skipped)";

/// The trust config stored on disk.
#[derive(Debug, Default, Deserialize, Serialize, Clone)]
pub struct TrustConfig {
    /// Trusted npm package names (e.g. `"esbuild"`, `"@scope/pkg"`).
    #[serde(default)]
    pub packages: Vec<String>,
}

impl TrustConfig {
    /// Load and merge project-local (`.oam/trust.json`) with global config --
    /// or, when `OAM_TRUST_FILE` names an absolute path, that one file in
    /// place of both.
    pub fn load(project_dir: &Path) -> Self {
        Self::load_with(project_dir, false)
    }

    /// [`load`], for the installer: `strict_scripts` only changes how a
    /// misconfigured trust source is reported -- a malformed or unreadable
    /// trust file, or an `OAM_TRUST_FILE` override that does not exist, queues
    /// an `OAM-PKG0007` warning that becomes an error saying strict mode is
    /// on. The optional global and project-local files stay silent when absent.
    pub fn load_with(project_dir: &Path, strict_scripts: bool) -> Self {
        load_with(
            project_dir,
            strict_scripts,
            trust_file_override_from(process_env),
        )
    }

    /// Load only the global config (`~/.config/oam/trust.json`).
    pub fn load_global() -> Self {
        load_global_with(false)
    }

    /// Load only the project-local config (`.oam/trust.json`).
    pub fn load_local(project_dir: &Path) -> Self {
        load_local_with(project_dir, false)
    }

    /// Return `true` if the package name is in the trust list.
    pub fn is_trusted(&self, name: &str) -> bool {
        self.packages.iter().any(|p| p == name)
    }

    /// Add a package name. Returns `true` if actually added (not already present).
    pub fn add(&mut self, name: &str) -> bool {
        if self.is_trusted(name) {
            return false;
        }
        self.packages.push(name.to_string());
        true
    }

    /// Remove all entries matching the package name. Returns `true` if any were removed.
    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.packages.len();
        self.packages.retain(|p| p != name);
        self.packages.len() < before
    }

    /// Save to the project-local path (`.oam/trust.json`).
    pub fn save_local(&self, project_dir: &Path) -> std::io::Result<()> {
        let path = project_dir.join(".oam").join("trust.json");
        save_config(self, &path)
    }

    /// Save to the global path (`~/.config/oam/trust.json`).
    pub fn save_global(&self) -> std::io::Result<()> {
        let path = global_trust_path().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "could not determine home directory",
            )
        })?;
        save_config(self, &path)
    }

    /// Return all entries (for `oam trust list`).
    pub fn entries(&self) -> &[String] {
        &self.packages
    }

    /// Return the path where global trust is stored (for display).
    pub fn global_path() -> Option<PathBuf> {
        global_trust_path()
    }
}

fn process_env(key: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(key)
}

fn global_trust_path() -> Option<PathBuf> {
    global_trust_path_from(process_env)
}

/// The global trust file for an environment read through `var`:
/// `$XDG_CONFIG_HOME/oam/trust.json`, else `<home>/.config/oam/trust.json`
/// with `<home>` from `HOME`, then `USERPROFILE`.
///
/// A variable that is EMPTY or not an absolute path counts as unset (the XDG
/// base-directory spec says to ignore such a value). Taken as written,
/// `XDG_CONFIG_HOME=` would make the "global" list `./oam/trust.json` --
/// read from, and saved into, whatever directory oam happens to run in.
fn global_trust_path_from(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    let absolute_dir = |key: &str| var(key).map(PathBuf::from).filter(|dir| dir.is_absolute());
    absolute_dir("XDG_CONFIG_HOME")
        .or_else(|| {
            absolute_dir("HOME")
                .or_else(|| absolute_dir("USERPROFILE"))
                .map(|home| home.join(".config"))
        })
        .map(|base| base.join("oam").join("trust.json"))
}

/// The trust file `OAM_TRUST_FILE` names, when that is an absolute path: the
/// file read IN PLACE of the global and project-local ones. An empty or
/// relative value is ignored, as it is for `XDG_CONFIG_HOME` in
/// [`global_trust_path_from`] -- a relative value would make the trust list
/// depend on the directory oam happened to run in.
fn trust_file_override_from(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    var("OAM_TRUST_FILE")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// The trust list the installer uses: the `OAM_TRUST_FILE` override when one
/// was given, else global merged with project-local. An override that does
/// not exist is reported (`OAM-PKG0007`); the optional files stay silent when
/// absent.
fn load_with(
    project_dir: &Path,
    strict_scripts: bool,
    override_path: Option<PathBuf>,
) -> TrustConfig {
    if let Some(path) = override_path {
        // An override the caller named explicitly (OAM_TRUST_FILE) and that
        // is not there is a misconfigured trust source, not the ordinary
        // absent optional file: same OAM-PKG0007 as an unreadable one -- a
        // warning normally, an error under strict mode. `metadata` follows
        // symlinks, so a dangling link counts as missing here; a path that
        // exists but cannot be read (a directory, no permission) falls
        // through to read_config's "could not be read" diagnostic. Only a
        // NotFound counts as missing: a permission-denied parent must reach
        // read_config rather than be misreported as absent.
        match std::fs::metadata(&path) {
            Ok(_) => return read_config(&path, strict_scripts).unwrap_or_default(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                queue_pkg0007(
                    strict_scripts,
                    format!(
                        "trust config at {} named by OAM_TRUST_FILE does not exist; treating it as empty, so no lifecycle script is trusted through it",
                        path.display()
                    ),
                );
                return TrustConfig::default();
            }
            Err(_) => return read_config(&path, strict_scripts).unwrap_or_default(),
        }
    }
    let mut merged = load_global_with(strict_scripts);
    let local = load_local_with(project_dir, strict_scripts);
    merged.packages.extend(local.packages);
    merged
}

fn load_global_with(strict_scripts: bool) -> TrustConfig {
    global_trust_path()
        .and_then(|p| read_config(&p, strict_scripts))
        .unwrap_or_default()
}

fn load_local_with(project_dir: &Path, strict_scripts: bool) -> TrustConfig {
    let path = project_dir.join(".oam").join("trust.json");
    read_config(&path, strict_scripts).unwrap_or_default()
}

fn read_config(path: &Path, strict_scripts: bool) -> Option<TrustConfig> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        // A path that is not there is the ordinary case for the optional
        // global and project-local files: an empty trust list, nothing to say.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            // Something IS at the path but cannot be read (a directory, a file
            // without read permission): the same skipped-scripts condition as
            // a malformed file -- OAM-PKG0007, an error under strict mode --
            // instead of silently treating a misconfigured path as trusting
            // nothing.
            queue_pkg0007(
                strict_scripts,
                format!(
                    "trust config at {} could not be read ({e}); treating it as empty, so no lifecycle script is trusted through it",
                    path.display()
                ),
            );
            return None;
        }
    };
    match serde_json::from_str(&content) {
        Ok(cfg) => Some(cfg),
        Err(e) => {
            queue_pkg0007(
                strict_scripts,
                format!(
                    "trust config at {} is malformed ({e}); treating it as empty, so no lifecycle script is trusted through it",
                    path.display()
                ),
            );
            None
        }
    }
}

/// A skipped-scripts condition (`OAM-PKG0007`): a warning normally, an error
/// under strict mode -- the CLI fails the command on any error among the
/// drained warnings. Queued, not printed: the loader never writes to stderr
/// itself (warnings.rs), so `oam install --json` stays JSONL. The CLI drains
/// the queue through its diagnostic renderer.
fn queue_pkg0007(strict_scripts: bool, message: String) {
    let (severity, note) = if strict_scripts {
        (oam_diagnostics::Severity::Error, STRICT_SCRIPTS_NOTE)
    } else {
        (oam_diagnostics::Severity::Warning, "")
    };
    crate::warnings::push(oam_diagnostics::Diagnostic::new(
        "OAM-PKG0007",
        severity,
        oam_diagnostics::Origin::Install,
        format!("{message}{note}"),
    ));
}

fn save_config(config: &TrustConfig, path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut content = serde_json::to_string_pretty(config).map_err(std::io::Error::other)?;
    content.push('\n');
    std::fs::write(path, content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    /// An environment made of the given pairs, as `global_trust_path_from`
    /// reads one.
    fn env_of(pairs: &[(&'static str, PathBuf)]) -> impl Fn(&str) -> Option<OsString> {
        let pairs = pairs.to_vec();
        move |key: &str| {
            pairs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.clone().into_os_string())
        }
    }

    #[test]
    fn global_trust_path_prefers_xdg_then_home_then_userprofile() {
        // Absolute on every platform (a drive-qualified path on Windows).
        let base = std::env::temp_dir();
        let xdg = base.join("xdg");
        let home = base.join("home");
        let profile = base.join("profile");
        assert_eq!(
            global_trust_path_from(env_of(&[
                ("XDG_CONFIG_HOME", xdg.clone()),
                ("HOME", home.clone()),
            ])),
            Some(xdg.join("oam").join("trust.json"))
        );
        assert_eq!(
            global_trust_path_from(env_of(&[
                ("HOME", home.clone()),
                ("USERPROFILE", profile.clone()),
            ])),
            Some(home.join(".config").join("oam").join("trust.json"))
        );
        assert_eq!(
            global_trust_path_from(env_of(&[("USERPROFILE", profile.clone())])),
            Some(profile.join(".config").join("oam").join("trust.json"))
        );
        assert_eq!(global_trust_path_from(env_of(&[])), None);
    }

    /// The global list is never a path relative to the working directory: an
    /// empty or relative variable counts as unset and the next source is used.
    #[test]
    fn empty_or_relative_config_dirs_count_as_unset() {
        let home = std::env::temp_dir().join("home");
        let via_home = Some(home.join(".config").join("oam").join("trust.json"));
        for unusable in ["", "relative/config", "."] {
            assert_eq!(
                global_trust_path_from(env_of(&[
                    ("XDG_CONFIG_HOME", PathBuf::from(unusable)),
                    ("HOME", home.clone()),
                ])),
                via_home,
                "XDG_CONFIG_HOME={unusable:?}"
            );
            // With nothing usable anywhere there is no global path at all,
            // rather than one under the current directory.
            assert_eq!(
                global_trust_path_from(env_of(&[
                    ("XDG_CONFIG_HOME", PathBuf::from(unusable)),
                    ("HOME", PathBuf::from(unusable)),
                    ("USERPROFILE", PathBuf::from(unusable)),
                ])),
                None,
                "{unusable:?}"
            );
            assert_eq!(
                global_trust_path_from(env_of(&[
                    ("HOME", PathBuf::from(unusable)),
                    ("USERPROFILE", home.clone()),
                ])),
                via_home,
                "HOME={unusable:?}"
            );
        }
    }

    /// `OAM_TRUST_FILE` is honored only when absolute; an empty or relative
    /// value counts as unset, as `XDG_CONFIG_HOME` does.
    #[test]
    fn trust_file_override_needs_an_absolute_path() {
        let abs = std::env::temp_dir()
            .join("oam-trust-file")
            .join("trust.json");
        assert_eq!(
            trust_file_override_from(env_of(&[("OAM_TRUST_FILE", abs.clone())])),
            Some(abs)
        );
        for unusable in ["", "trust.json", "./trust.json", "relative/dir/trust.json"] {
            assert_eq!(
                trust_file_override_from(env_of(&[("OAM_TRUST_FILE", PathBuf::from(unusable))])),
                None,
                "OAM_TRUST_FILE={unusable:?}"
            );
        }
        assert_eq!(trust_file_override_from(env_of(&[])), None);
    }

    /// The override REPLACES both default files: a package trusted in the
    /// project-local `.oam/trust.json` is not trusted when the override names
    /// a different list, and vice versa.
    #[test]
    fn trust_file_override_replaces_global_and_local() {
        let _serial = crate::warnings::test_serial();
        let _ = crate::warnings::take_warnings();
        let dir = std::env::temp_dir().join(format!(
            "oam-trust-override-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let project = dir.join("project");
        std::fs::create_dir_all(project.join(".oam")).unwrap();
        std::fs::write(
            project.join(".oam").join("trust.json"),
            r#"{"packages":["local-pkg"]}"#,
        )
        .unwrap();
        let override_path = dir.join("override-trust.json");
        std::fs::write(&override_path, r#"{"packages":["override-pkg"]}"#).unwrap();

        let loaded = load_with(&project, false, Some(override_path.clone()));
        assert!(loaded.is_trusted("override-pkg"));
        assert!(
            !loaded.is_trusted("local-pkg"),
            "the override replaces the project-local file, it does not merge with it"
        );

        // A missing override file loads as empty (not as the default files)
        // and is reported: OAM-PKG0007, a warning normally and an error under
        // strict mode.
        let missing = load_with(&project, false, Some(dir.join("nope.json")));
        assert!(!missing.is_trusted("local-pkg"));
        assert!(!missing.is_trusted("override-pkg"));
        let warnings = crate::warnings::take_warnings();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "OAM-PKG0007");
        assert_eq!(warnings[0].severity, oam_diagnostics::Severity::Warning);
        assert!(
            warnings[0].message.contains("does not exist"),
            "{}",
            warnings[0].message
        );
        assert!(
            warnings[0].message.contains("OAM_TRUST_FILE"),
            "{}",
            warnings[0].message
        );
        assert!(!warnings[0].message.contains("strict mode"));

        let missing_strict = load_with(&project, true, Some(dir.join("nope.json")));
        assert!(!missing_strict.is_trusted("local-pkg"));
        assert!(!missing_strict.is_trusted("override-pkg"));
        let errors = crate::warnings::take_warnings();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].code, "OAM-PKG0007");
        assert_eq!(errors[0].severity, oam_diagnostics::Severity::Error);
        assert!(
            errors[0].message.contains("strict mode is on"),
            "{}",
            errors[0].message
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A malformed trust file keeps the OAM-PKG0007 warning normally, and
    /// under strict mode is queued as an Error that says strict mode is on.
    #[test]
    fn malformed_trust_file_is_a_warning_or_an_error_under_strict() {
        let _serial = crate::warnings::test_serial();
        let dir = std::env::temp_dir().join(format!(
            "oam-trust-malformed-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("trust.json");
        std::fs::write(&path, "{ not json").unwrap();

        let _ = crate::warnings::take_warnings();
        assert!(read_config(&path, false).is_none());
        let warnings = crate::warnings::take_warnings();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "OAM-PKG0007");
        assert_eq!(warnings[0].severity, oam_diagnostics::Severity::Warning);
        assert!(!warnings[0].message.contains("strict mode"));

        assert!(read_config(&path, true).is_none());
        let errors = crate::warnings::take_warnings();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].code, "OAM-PKG0007");
        assert_eq!(errors[0].severity, oam_diagnostics::Severity::Error);
        assert!(
            errors[0].message.contains("strict mode is on"),
            "{}",
            errors[0].message
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An `--allow-scripts` name is added to the in-memory list without
    /// touching any file, and a comma-separated value is split and trimmed.
    #[test]
    fn allow_scripts_splits_commas_and_trims() {
        let opts = crate::install::InstallOptions {
            allow_scripts: vec![" esbuild , @scope/pkg ".to_string(), "other".to_string()],
            strict_scripts: false,
            strict_scripts_from_env: false,
        };
        assert_eq!(
            opts.allow_script_names(),
            vec!["esbuild", "@scope/pkg", "other"]
        );
        let empty = crate::install::InstallOptions {
            allow_scripts: vec![" , ".to_string()],
            strict_scripts: false,
            strict_scripts_from_env: false,
        };
        assert!(empty.allow_script_names().is_empty());
    }

    /// A trust path that exists but cannot be read (here a directory) is the
    /// same skipped-scripts condition as a malformed file: OAM-PKG0007, a
    /// warning normally and an error under strict mode -- never silent.
    #[test]
    fn unreadable_trust_path_is_a_warning_or_an_error_under_strict() {
        let _serial = crate::warnings::test_serial();
        let dir = std::env::temp_dir().join(format!(
            "oam-trust-unreadable-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        // A directory named trust.json: read_to_string fails with something
        // other than NotFound on every platform.
        let path = dir.join("trust.json");
        std::fs::create_dir_all(&path).unwrap();

        let _ = crate::warnings::take_warnings();
        assert!(read_config(&path, false).is_none());
        let warnings = crate::warnings::take_warnings();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "OAM-PKG0007");
        assert_eq!(warnings[0].severity, oam_diagnostics::Severity::Warning);
        assert!(
            warnings[0].message.contains("could not be read"),
            "{}",
            warnings[0].message
        );
        assert!(!warnings[0].message.contains("strict mode"));

        assert!(read_config(&path, true).is_none());
        let errors = crate::warnings::take_warnings();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].code, "OAM-PKG0007");
        assert_eq!(errors[0].severity, oam_diagnostics::Severity::Error);
        assert!(
            errors[0].message.contains("strict mode is on"),
            "{}",
            errors[0].message
        );

        // A path that is simply absent stays silent (the optional files).
        let missing = dir.join("nope.json");
        let _ = crate::warnings::take_warnings();
        assert!(read_config(&missing, true).is_none());
        assert!(crate::warnings::take_warnings().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An `OAM_TRUST_FILE` override that exists but cannot be read (a
    /// directory) is reported by `load_with` as "could not be read", never as
    /// missing; a dangling symlink counts as missing (`metadata` follows
    /// links). Both are OAM-PKG0007, an error under strict mode.
    #[test]
    fn trust_file_override_unreadable_or_dangling_is_a_warning_or_an_error_under_strict() {
        let _serial = crate::warnings::test_serial();
        let dir = std::env::temp_dir().join(format!(
            "oam-trust-override-unreadable-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();

        // A directory at the override path: metadata succeeds, and
        // read_config's read_to_string fails with something other than
        // NotFound on every platform.
        let unreadable = dir.join("override-trust.json");
        std::fs::create_dir_all(&unreadable).unwrap();
        let _ = crate::warnings::take_warnings();
        let loaded = load_with(&project, false, Some(unreadable.clone()));
        assert!(!loaded.is_trusted("anything"));
        let warnings = crate::warnings::take_warnings();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "OAM-PKG0007");
        assert_eq!(warnings[0].severity, oam_diagnostics::Severity::Warning);
        assert!(
            warnings[0].message.contains("could not be read"),
            "{}",
            warnings[0].message
        );
        assert!(
            !warnings[0].message.contains("does not exist"),
            "{}",
            warnings[0].message
        );
        assert!(!warnings[0].message.contains("strict mode"));

        let _ = crate::warnings::take_warnings();
        let loaded_strict = load_with(&project, true, Some(unreadable));
        assert!(!loaded_strict.is_trusted("anything"));
        let errors = crate::warnings::take_warnings();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].code, "OAM-PKG0007");
        assert_eq!(errors[0].severity, oam_diagnostics::Severity::Error);
        assert!(
            errors[0].message.contains("could not be read"),
            "{}",
            errors[0].message
        );
        assert!(
            errors[0].message.contains("strict mode is on"),
            "{}",
            errors[0].message
        );

        // A dangling symlink: metadata follows the link and reports NotFound,
        // so the override is reported as missing, not unreadable.
        #[cfg(unix)]
        {
            let dangling = dir.join("dangling-trust.json");
            std::os::unix::fs::symlink(dir.join("no-such-target.json"), &dangling).unwrap();
            let _ = crate::warnings::take_warnings();
            let loaded = load_with(&project, false, Some(dangling.clone()));
            assert!(!loaded.is_trusted("anything"));
            let warnings = crate::warnings::take_warnings();
            assert_eq!(warnings.len(), 1);
            assert_eq!(warnings[0].code, "OAM-PKG0007");
            assert_eq!(warnings[0].severity, oam_diagnostics::Severity::Warning);
            assert!(
                warnings[0].message.contains("does not exist"),
                "{}",
                warnings[0].message
            );
            assert!(
                warnings[0].message.contains("OAM_TRUST_FILE"),
                "{}",
                warnings[0].message
            );
            assert!(
                !warnings[0].message.contains("could not be read"),
                "{}",
                warnings[0].message
            );
            assert!(!warnings[0].message.contains("strict mode"));

            let _ = crate::warnings::take_warnings();
            let loaded_strict = load_with(&project, true, Some(dangling));
            assert!(!loaded_strict.is_trusted("anything"));
            let errors = crate::warnings::take_warnings();
            assert_eq!(errors.len(), 1);
            assert_eq!(errors[0].code, "OAM-PKG0007");
            assert_eq!(errors[0].severity, oam_diagnostics::Severity::Error);
            assert!(
                errors[0].message.contains("does not exist"),
                "{}",
                errors[0].message
            );
            assert!(
                errors[0].message.contains("strict mode is on"),
                "{}",
                errors[0].message
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
