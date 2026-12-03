//! The suite's temp root must not sit inside somebody else's project.
//!
//! Every test target here writes its files into a run directory under the
//! system temp directory, and oam resolves project state UPWARD from a
//! script's directory: `package.json` (`type`, `exports`, `imports`) decides
//! whether a typeless `.js` is ESM or CJS, `package-lock.json` and
//! `node_modules` answer a bare specifier, `tsconfig.json` / `jsconfig.json`
//! drive `oam check` / `oam run`. The directories above the run directory are
//! not the suite's, so a stray file up there silently changes what a test
//! measures -- twice, and both times it looked like a regression in the code
//! under test:
//!
//! - 2026-11-29: another project's `package-lock.json` in `%TEMP%` made
//!   `install_missing_lockfile_fails` install 10 packages instead of failing.
//! - 2026-11-11: a stray `/package.json` with `"type": "module"` broke four
//!   e2e tests in WSL.
//!
//! [`assert_clean_ancestors`] walks from the run directory up to the
//! filesystem root when it is first created, and REFUSES to run the suite if
//! it finds any of [`FOREIGN_ENTRIES`] there -- naming the file and the two
//! ways out. `OAM_E2E_ALLOW_FOREIGN_ANCESTORS=1` downgrades the refusal to a
//! one-time warning, for a host whose temp directory genuinely sits inside a
//! project.
//!
//! Not a test target: cargo builds only the files directly under `tests/` as
//! tests, and each target includes this with `mod temp_guard;`. Targets use
//! different subsets (the guard itself, the scan, the message builders).
#![allow(dead_code)]

use std::path::{Path, PathBuf};

/// What makes a directory a project root, from the point of view of something
/// resolving upward from inside it. Every one of these is read by oam from a
/// script's directory or an ancestor of it.
pub const FOREIGN_ENTRIES: &[&str] = &[
    "package.json",
    "package-lock.json",
    "node_modules",
    "tsconfig.json",
    "jsconfig.json",
];

/// The opt-out, for a host whose temp directory genuinely sits inside a
/// project: the suite then runs against that project's state on purpose,
/// with a warning, instead of refusing.
pub const ALLOW_ENV: &str = "OAM_E2E_ALLOW_FOREIGN_ANCESTORS";

/// True when [`ALLOW_ENV`] is exactly `1` (the spelling `env_flag_set` in
/// e2e.rs uses for `OAM_E2E_REQUIRE_NODE` and friends).
pub fn allow_foreign_ancestors() -> bool {
    std::env::var_os(ALLOW_ENV).is_some_and(|value| value == "1")
}

/// What a foreign entry changes about what a test measures, for the refusal
/// message. One clause per name in [`FOREIGN_ENTRIES`], so the message says
/// why THIS file matters rather than listing all five.
pub fn foreign_entry_effect(name: &str) -> &'static str {
    match name {
        "package.json" => {
            "it decides whether a typeless .js is ESM or CJS, and supplies exports/imports"
        }
        "package-lock.json" => "it is what `oam install` resolves against",
        "node_modules" => "it answers bare specifiers",
        "tsconfig.json" | "jsconfig.json" => {
            "it is what `oam check` / `oam run` type-check against"
        }
        _ => "oam resolves it upward from a script's directory",
    }
}

/// The nearest foreign entry above `dir`, or `None` when every ancestor up to
/// the filesystem root is clean.
///
/// `dir` itself is not scanned: it is the suite's own run directory, which
/// legitimately holds a `package.json` or a `node_modules` for the test that
/// planted it. The walk starts at the parent and goes up, nearest first, so
/// the entry that answers a lookup wins over a farther one -- the same order
/// the resolver uses. `lstat`, not `stat`: a `node_modules` symlink or
/// junction is foreign state whether or not its target is reachable.
pub fn foreign_ancestor_entry(dir: &Path) -> Option<PathBuf> {
    let mut current = dir.parent();
    while let Some(ancestor) = current {
        for name in FOREIGN_ENTRIES {
            let candidate = ancestor.join(name);
            if candidate.symlink_metadata().is_ok() {
                return Some(candidate);
            }
        }
        current = ancestor.parent();
    }
    None
}

/// `<path>` plus the file name's effect, for the refusal message.
pub fn describe_foreign_entry(entry: &Path) -> String {
    let name = entry
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!("{} -- {}", entry.display(), foreign_entry_effect(&name))
}

/// The text [`assert_clean_ancestors`] panics with.
pub fn refusal_message(entry: &Path, dir: &Path) -> String {
    format!(
        "REFUSING to run the e2e suite: a foreign project file sits above its run directory.\n\
         \n\
         \x20 run directory: {}\n\
         \x20 found:         {}\n\
         \n\
         That file is not the suite's, and oam resolves project state upward from a test's \
         directory, so a test here measures foreign state. Two ways out:\n\
         \x20 - remove {}, or\n\
         \x20 - point TEMP (TMPDIR on unix) at a directory with no project files above it.\n\
         On a host whose temp directory genuinely sits inside a project, set {ALLOW_ENV}=1 to \
         run anyway, with a warning.",
        dir.display(),
        describe_foreign_entry(entry),
        entry.display(),
    )
}

/// The text [`assert_clean_ancestors`] warns with when the opt-out is set.
pub fn warning_message(entry: &Path, dir: &Path) -> String {
    format!(
        "warning: {ALLOW_ENV}=1: a foreign project file sits above the e2e run directory.\n\
         \x20 run directory: {}\n\
         \x20 found:         {}\n\
         oam resolves project state upward, so this suite is measuring that project's state, \
         not its own. Unset {ALLOW_ENV} to fail here instead.",
        dir.display(),
        describe_foreign_entry(entry),
    )
}

/// Refuse to run the suite when a foreign entry sits above `dir`.
///
/// Call this where a run directory is first created, before any test writes
/// into it: a refusal then lands before the first `oam` invocation, instead of
/// turning into a mystery failure inside a test that was measuring something
/// else. Under [`ALLOW_ENV`] the refusal becomes a warning, printed once per
/// process.
pub fn assert_clean_ancestors(dir: &Path) {
    let Some(entry) = foreign_ancestor_entry(dir) else {
        return;
    };
    if allow_foreign_ancestors() {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| eprintln!("{}", warning_message(&entry, dir)));
        return;
    }
    panic!("{}", refusal_message(&entry, dir));
}

// The guard's own behaviour, at the level it is called: the walk, the
// nearest-first order, the refusal, and the opt-out's warning. A test target
// includes this module; a target that does not (the wire targets, which reach
// the guard through `wire_bin`) simply does not run these.
#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway tree with `entries` in its top level. The fixture's own
    /// entry is the NEAREST ancestor of the run directory below it, so what
    /// the guard reports never depends on what sits above the temp dir on the
    /// host running this.
    fn fixture(tag: &str, entries: &[&str]) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("oam-guard-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        for entry in entries {
            let path = root.join(entry);
            if *entry == "node_modules" {
                std::fs::create_dir_all(&path).unwrap();
            } else {
                std::fs::write(&path, "{}").unwrap();
            }
        }
        root
    }

    #[test]
    fn every_foreign_entry_is_found_and_named() {
        for entry in FOREIGN_ENTRIES {
            let root = fixture("names", &[entry]);
            let run_dir = root.join("oam-e2e-run");
            std::fs::create_dir_all(&run_dir).unwrap();

            let found = foreign_ancestor_entry(&run_dir)
                .unwrap_or_else(|| panic!("{entry} above the run dir must be found"));
            assert_eq!(found, root.join(entry), "the nearest entry must be named");
            let message = refusal_message(&found, &run_dir);
            assert!(
                message.contains(&root.join(entry).display().to_string()),
                "the refusal must name the file: {message}"
            );
            assert!(
                message.contains(ALLOW_ENV) && message.contains("TMPDIR"),
                "the refusal must name the opt-out and the way out: {message}"
            );

            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    #[test]
    fn the_run_dirs_own_files_are_not_foreign() {
        let root = fixture("self", &[]);
        let run_dir = root.join("oam-e2e-run");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join("package.json"), r#"{"type":"module"}"#).unwrap();
        std::fs::create_dir_all(run_dir.join("node_modules")).unwrap();

        let found = foreign_ancestor_entry(&run_dir);
        assert!(
            found
                .as_deref()
                .is_none_or(|entry| !entry.starts_with(&run_dir)),
            "the run directory's own files are not foreign: {found:?}"
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_nearest_ancestor_wins() {
        let root = fixture("nearest", &["node_modules"]);
        let middle = root.join("middle");
        std::fs::create_dir_all(&middle).unwrap();
        std::fs::write(middle.join("package.json"), "{}").unwrap();
        let run_dir = middle.join("oam-e2e-run");
        std::fs::create_dir_all(&run_dir).unwrap();

        assert_eq!(
            foreign_ancestor_entry(&run_dir),
            Some(middle.join("package.json")),
            "the nearest ancestor's entry must win"
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_opt_out_warning_names_the_flag_and_the_file() {
        let root = fixture("optout", &["tsconfig.json"]);
        let run_dir = root.join("oam-e2e-run");
        std::fs::create_dir_all(&run_dir).unwrap();

        let found = foreign_ancestor_entry(&run_dir).unwrap();
        let warning = warning_message(&found, &run_dir);
        assert!(
            warning.contains(ALLOW_ENV),
            "the warning must name the flag: {warning}"
        );
        assert!(
            warning.contains(&root.join("tsconfig.json").display().to_string()),
            "the warning must name the file: {warning}"
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The walk uses `symlink_metadata` (`lstat`), so a foreign entry that is a
    /// symlink with no reachable target is still foreign state: the resolver
    /// would follow it, and a `stat`-based walk would miss exactly the case
    /// this guard exists for.
    #[cfg(unix)]
    #[test]
    fn a_dangling_foreign_symlink_is_still_foreign() {
        let root = fixture("dangling", &[]);
        let run_dir = root.join("oam-e2e-run");
        std::fs::create_dir_all(&run_dir).unwrap();
        // No target: `stat` fails, `lstat` succeeds.
        std::os::unix::fs::symlink(root.join("nowhere"), root.join("node_modules")).unwrap();
        assert!(
            std::fs::metadata(root.join("node_modules")).is_err(),
            "the fixture's link must dangle, or this proves nothing"
        );

        assert_eq!(
            foreign_ancestor_entry(&run_dir),
            Some(root.join("node_modules")),
            "a dangling symlink named like a foreign entry is still foreign"
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Every name in [`FOREIGN_ENTRIES`] has its own clause, so the refusal
    /// says why THAT file matters. The `_` arm is a maintenance guard for a
    /// name added without one -- this pins that no current entry falls into
    /// it, which is what a test of a fallback arm can honestly assert.
    #[test]
    fn every_foreign_entry_has_its_own_effect_clause() {
        let fallback = foreign_entry_effect("not-a-foreign-entry");
        for entry in FOREIGN_ENTRIES {
            assert_ne!(
                foreign_entry_effect(entry),
                fallback,
                "{entry} falls into the catch-all clause -- give it its own"
            );
        }
    }
}
