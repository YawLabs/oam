//! ETag packument disk cache: a packument a registry already served, kept
//! on disk with the validator (`ETag`) that names it, so the next run asks
//! the registry whether it changed (`If-None-Match`) instead of downloading
//! it again.
//!
//! Before this, every `oam install` that needed a packument -- a non-frozen
//! install, `oam add`, `oam update` -- paid a full body download for every
//! package the lockfile did not pin, even when the packument had not changed
//! since the last run.
//!
//! # Layout, and why the key is a hash
//!
//! `<cache_root>/packuments/<sha256 hex>.json`, where the hash covers the
//! registry base URL, the package name and the `Accept` variant (the
//! abbreviated corgi document and the full JSON document are different
//! documents with different validators, so they must never share an entry).
//! Each file is `{"etag": "...", "packument": {...}}`. The hash is hex, so no
//! package name -- scoped, legacy, or hostile -- can address a path outside
//! the cache directory.
//!
//! # What is cached, and what is NOT
//!
//! Only a successful response that carried an `ETag` is cached: without a
//! validator there is nothing to revalidate against, and serving an
//! unvalidated body would be a stale answer when the registry changes. A
//! response to an `If-None-Match` request is either `304 Not Modified` (the
//! stored document is still current: served from disk, no body) or a fresh
//! `200` (stored again with its new validator; a `200` with no `ETag` removes
//! the entry rather than leave an old body behind).
//!
//! A registry with a credential configured is never read from or written to
//! the disk cache: a token grants access to documents the anonymous cache
//! entry did not see, and keying a shared cache by credential is a hazard
//! not worth taking for the small win. Such registries fetch fresh every
//! time, as before.
//!
//! Every filesystem failure is a silent miss (read, write or create): the
//! network fetch is always correct, so the cache is a pure accelerator, like
//! the tarball cache.
//!
//! # What is NOT here
//!
//! No age/size eviction (`oam cache clean` removes the whole root), and no
//! stale-on-error fallback: a packument that cannot be revalidated is an
//! error, not a reason to resolve against an old document.

use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Environment switch, read per call rather than cached: the resolver asks
/// once per package, which is not a hot loop, and a per-process cache would
/// make the e2e suite's env manipulation unreliable.
fn enabled() -> bool {
    !disabled_by(std::env::var("OAM_PACKUMENT_CACHE").ok().as_deref())
}

/// Whether `value` asks for the cache off. Apart from the environment so it
/// can be tested without one (this crate forbids `unsafe`, so `set_var` is
/// not available).
fn disabled_by(value: Option<&str>) -> bool {
    matches!(value, Some("0" | "off" | "false" | "no"))
}

/// The packument cache directory that should be used for this process, when
/// the switch is on and a directory was supplied: `Some(dir)` when enabled,
/// `None` when `OAM_PACKUMENT_CACHE=0|off|false|no`.
///
/// The directory itself is resolved by the caller and passed in (the CLI
/// takes `<cache_root>/packuments` beside the tarball cache), the same
/// injection style as the HTTP client: this crate does not own the
/// platform cache-root derivation.
pub fn active_dir(dir: Option<PathBuf>) -> Option<PathBuf> {
    if !enabled() { None } else { dir }
}

/// A cache entry: the validator the registry sent with the document, and the
/// document itself.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// The `ETag` header value verbatim (e.g. `W/"abc"`).
    pub etag: String,
    /// The parsed packument.
    pub packument: Value,
}

/// The cache file key for one (registry base, package, Accept variant):
/// sha256 hex of the three, NUL-separated so no two distinct triples can
/// concatenate to the same input.
pub fn key(registry_base: &str, name: &str, accept: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(registry_base.as_bytes());
    hasher.update([0u8]);
    hasher.update(name.as_bytes());
    hasher.update([0u8]);
    hasher.update(accept.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Path of `key` in `dir`.
fn path_for(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.json"))
}

/// Whether `etag` is safe to store and later send as a header value: non-empty,
/// short, and made only of visible ASCII bytes (no controls -- a hostile or
/// corrupt cache file must not be able to inject a header).
fn etag_is_safe(etag: &str) -> bool {
    !etag.is_empty() && etag.len() <= 512 && etag.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

/// Reads the cache entry for `key` from `dir`, or `None` on any miss.
///
/// A file that does not parse, does not have the expected shape, or carries
/// an unsafe validator is treated as a miss and REMOVED, so a poisoned or
/// half-written entry cannot be read again on the next run.
pub fn load(dir: &Path, key: &str) -> Option<Entry> {
    let path = path_for(dir, key);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(_) => return None,
    };
    let parsed = match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) => value,
        Err(_) => {
            let _ = std::fs::remove_file(&path);
            return None;
        }
    };
    let etag = parsed.get("etag").and_then(Value::as_str);
    let packument = parsed.get("packument");
    match (etag, packument) {
        (Some(etag), Some(packument)) if etag_is_safe(etag) && packument.is_object() => {
            Some(Entry {
                etag: etag.to_owned(),
                packument: packument.clone(),
            })
        }
        _ => {
            let _ = std::fs::remove_file(&path);
            None
        }
    }
}

/// Stores `packument` under `key` in `dir` with validator `etag`.
///
/// Best-effort: any failure (an unsafe or empty validator, an unwritable
/// directory) leaves no entry and returns without an error, because a cache
/// miss only costs a future download.
pub fn store(dir: &Path, key: &str, etag: &str, packument: &Value) {
    if !etag_is_safe(etag) {
        return;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let body = serde_json::json!({ "etag": etag, "packument": packument });
    let bytes = match serde_json::to_vec(&body) {
        Ok(bytes) => bytes,
        Err(_) => return,
    };
    let _ = crate::atomic::write_atomic(&path_for(dir, key), &bytes);
}

/// Removes the entry for `key` from `dir`, if any. Used when a revalidation
/// comes back `200` with no validator: the old body must not be served again.
pub fn remove(dir: &Path, key: &str) {
    let _ = std::fs::remove_file(path_for(dir, key));
}

/// Number of cached packuments and their total bytes, for `oam cache info`.
/// `None` when the directory cannot be read (no cache there yet).
pub fn stats(dir: &Path) -> Option<(usize, u64)> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut count = 0usize;
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_str().unwrap_or("");
        // Temp siblings of an interrupted atomic write are not entries.
        if name.ends_with(".tmp") {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            count += 1;
            bytes += meta.len();
        }
    }
    Some((count, bytes))
}

/// Removes the whole packument cache directory (`oam cache clean`). A missing
/// directory is success. Returns the directory removed, when there was one.
pub fn clean(dir: &Path) -> std::io::Result<Option<PathBuf>> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(Some(dir.to_path_buf())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scratch(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "oam-packument-cache-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_switch_values_are_the_tarball_cache_ones() {
        for off in ["0", "off", "false", "no"] {
            assert!(disabled_by(Some(off)), "{off:?} must turn the cache off");
        }
        for on in [None, Some(""), Some("1"), Some("on"), Some("yes")] {
            assert!(!disabled_by(on), "{on:?} must leave the cache on");
        }
    }

    #[test]
    fn the_key_separates_registry_name_and_accept_variant() {
        let base = key("https://registry.example.test", "left-pad", "corgi");
        assert_eq!(base.len(), 64, "sha256 hex");
        assert_eq!(
            base,
            key("https://registry.example.test", "left-pad", "corgi"),
            "deterministic"
        );
        assert_ne!(
            base,
            key("https://other.example.test", "left-pad", "corgi"),
            "different registry"
        );
        assert_ne!(
            base,
            key("https://registry.example.test", "ms", "corgi"),
            "different package"
        );
        assert_ne!(
            base,
            key("https://registry.example.test", "left-pad", "full"),
            "the abbreviated and full documents are different documents"
        );
        // NUL separation: ("ab","c") and ("a","bc") must not collide.
        assert_ne!(
            key("https://registry.example.test", "ab", "c"),
            key("https://registry.example.test", "a", "bc")
        );
    }

    #[test]
    fn store_then_load_round_trips_and_is_keyed() {
        let dir = scratch("roundtrip");
        let doc = json!({"name": "left-pad", "versions": {"1.0.0": {}}});
        let k = key("https://r.example.test", "left-pad", "corgi");
        store(&dir, &k, "W/\"abc\"", &doc);
        let entry = load(&dir, &k).expect("a hit");
        assert_eq!(entry.etag, "W/\"abc\"");
        assert_eq!(entry.packument, doc);
        assert!(load(&dir, "0".repeat(64).as_str()).is_none(), "other key");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_entry_is_a_miss_and_is_removed() {
        let dir = scratch("corrupt");
        let k = key("https://r.example.test", "left-pad", "corgi");
        let path = path_for(&dir, &k);
        for bad in [b"not json".as_slice(), b"{\"etag\": \"x\"}".as_slice()] {
            std::fs::write(&path, bad).unwrap();
            assert!(load(&dir, &k).is_none(), "{bad:?} must be a miss");
            assert!(!path.exists(), "the bad entry is removed");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unsafe_validator_is_never_stored_or_sent() {
        let dir = scratch("etag");
        let k = key("https://r.example.test", "x", "corgi");
        let doc = json!({"name": "x"});
        for bad in ["", "W/\"a\"\r\nX-Evil: 1", "a\nb", "a\u{7f}b"] {
            store(&dir, &k, bad, &doc);
            assert!(load(&dir, &k).is_none(), "{bad:?} must not be stored");
        }
        // A hand-planted file with an unsafe validator is a miss and removed.
        std::fs::write(
            path_for(&dir, &k),
            serde_json::to_vec(&json!({"etag": "a\r\nb", "packument": doc})).unwrap(),
        )
        .unwrap();
        assert!(load(&dir, &k).is_none());
        assert!(!path_for(&dir, &k).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stats_counts_entries_and_clean_removes_them() {
        let dir = scratch("stats");
        let k = key("https://r.example.test", "left-pad", "corgi");
        store(&dir, &k, "W/\"a\"", &json!({"name": "left-pad"}));
        let (count, bytes) = stats(&dir).expect("stats");
        assert_eq!(count, 1);
        assert!(bytes > 0);
        let removed = clean(&dir).expect("clean").expect("a directory");
        assert_eq!(removed, dir);
        assert!(!dir.exists());
        assert_eq!(stats(&dir), None, "no directory means no stats");
        assert!(clean(&dir).expect("clean of a missing dir").is_none());
    }
}
