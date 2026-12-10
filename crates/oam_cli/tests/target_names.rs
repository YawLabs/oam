//! No cargo target in the workspace may carry a name Windows treats as an
//! installer.
//!
//! UAC's installer detection marks any exe WITHOUT a requestedExecutionLevel
//! manifest as needing elevation when its file name contains `install`,
//! `setup`, `update` or `patch` (case-insensitive). Cargo's test, bench and
//! example executables carry no manifest, so such a binary is refused at
//! launch with os error 740 ("The requested operation requires elevation") --
//! the test never runs, and the whole `cargo test` fails on a Windows box
//! while every other platform is green. That is how
//! `oam_loader/tests/install_live_registry.rs` broke the local release gate
//! (renamed to `tarball_cache_live_registry.rs`).
//!
//! The check is on the TARGET name, the thing that becomes the exe's file
//! name: `tests/<name>.rs`, `tests/<name>/main.rs` (and the same for `benches`
//! and `examples`), and `src/bin/<name>.rs` / `src/bin/<name>/main.rs`.
//! Explicit `[[test]]`/`[[bin]]` `name =` overrides are checked too.

use std::fs;
use std::path::{Path, PathBuf};

const UAC_WORDS: [&str; 4] = ["install", "setup", "update", "patch"];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

/// Target names auto-discovered from one target directory.
fn discovered(dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            if path.join("main.rs").is_file() {
                out.push((name, path));
            }
        } else if let Some(stem) = name.strip_suffix(".rs") {
            out.push((stem.to_string(), path));
        }
    }
}

/// `name = "..."` lines inside `[[test]]`, `[[bench]]`, `[[example]]` and
/// `[[bin]]` tables of one manifest.
fn declared(manifest: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(text) = fs::read_to_string(manifest) else {
        return;
    };
    let mut in_target = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_target = matches!(line, "[[test]]" | "[[bench]]" | "[[example]]" | "[[bin]]");
            continue;
        }
        if !in_target {
            continue;
        }
        if let Some(rest) = line.strip_prefix("name") {
            let rest = rest.trim_start();
            if let Some(value) = rest.strip_prefix('=') {
                let value = value.trim().trim_matches('"');
                out.push((value.to_string(), manifest.to_path_buf()));
            }
        }
    }
}

#[test]
fn no_target_name_trips_windows_installer_detection() {
    let root = workspace_root();
    let crates = root.join("crates");
    let mut targets = Vec::new();
    let mut crate_count = 0;
    for entry in fs::read_dir(&crates).expect("crates/").flatten() {
        let krate = entry.path();
        if !krate.join("Cargo.toml").is_file() {
            continue;
        }
        crate_count += 1;
        for sub in ["tests", "benches", "examples", "src/bin"] {
            discovered(&krate.join(sub), &mut targets);
        }
        declared(&krate.join("Cargo.toml"), &mut targets);
    }
    declared(&root.join("Cargo.toml"), &mut targets);

    // A walk that found nothing would pass vacuously; this file itself is a
    // target, so an empty list means the walk is broken, not that it is clean.
    assert!(
        crate_count > 0,
        "found no crates under {}",
        crates.display()
    );
    assert!(
        targets.iter().any(|(name, _)| name == "target_names"),
        "the walk did not find this test's own target -- it is not looking where cargo does"
    );

    let offenders: Vec<String> = targets
        .iter()
        .filter_map(|(name, path)| {
            let lower = name.to_ascii_lowercase();
            UAC_WORDS
                .iter()
                .find(|w| lower.contains(*w))
                .map(|w| format!("  {name} ({}) contains \"{w}\"", path.display()))
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "cargo target names Windows UAC will refuse to launch without elevation (os error 740):\n{}\n\
         rename them so the name avoids {UAC_WORDS:?}",
        offenders.join("\n")
    );
}
