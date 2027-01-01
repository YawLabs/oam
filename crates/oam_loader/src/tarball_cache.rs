//! Content-addressed tarball cache: a downloaded package tarball, kept on
//! disk under the integrity hash that names its contents.
//!
//! Before this, every cold install re-downloaded every tarball -- an
//! `oam install` in a fresh clone of a large tree paid the full network cost
//! even when the same bytes had been fetched minutes earlier for another
//! project. That is the one gap the design's M3 named, and this closes it.
//!
//! # Layout, and why the key is the integrity
//!
//! `<cache_root>/tarballs/<encoded-integrity>`, where the name is the SRI
//! integrity string the lockfile records, percent-encoded so a base64 `/`
//! cannot make the name a path (see `file_name_for` -- a PLAIN `/`-containing
//! integrity rejected outright would make the cache a no-op for 176 of the
//! 276 integrities in this repo). The tarball bytes are what npm's `integrity`
//! field hashes, so the integrity is a content address: a hit is the bytes the
//! lockfile asked for, verified against the integrity STRING the caller
//! passes, with no sidecar, no mtime, no version string. This mirrors the
//! transpile cache's "existence is freshness" rule.
//!
//! # Re-verification on EVERY read, not just on write
//!
//! A cache file is attacker-adjacent: it lives in a shared cache root and
//! survives between runs. So a read hashes the bytes against the `integrity`
//! STRING the caller passes -- never the file name, which is only an encoding
//! of it -- and treats a mismatch as a miss (delete it, re-download). A cache
//! that trusted its own names would be a code-execution vector -- the same
//! reason the transpile cache verifies its artifacts on every read. `verify`
//! is the caller's own integrity check, so this module does not need to know
//! the hash algorithms; it only stores and fetches bytes.
//!
//! The caller hashes each tarball ONCE per install path: a [`get_in`] hit is
//! hashed by `get_in` and returned without a second check, and a download is
//! hashed once by the caller, which then stores the verified bytes through
//! [`put_verified`] (no second hash on the way into the cache). [`put_in`]
//! keeps the verify-then-store contract for callers that have not hashed the
//! bytes yet.
//!
//! # What is NOT here
//!
//! No eviction by age or size (`oam cache clean` removes the whole root, and
//! a `.tmp-<pid>-<seq>` orphan from an interrupted write is swept on the next
//! store in the same directory). No packument/ETag cache. Tarballs are
//! prefetched with bounded concurrency: a bounded lookahead window of
//! `PREFETCH_CONCURRENCY` in `install.rs` keeps downloads overlapping while
//! buffered bytes stay bounded. Each remaining omission is a named gap, not an
//! approximation.

use std::path::{Path, PathBuf};

use oam_diagnostics::own_files::{self, Audience};

/// Environment switch, read per call rather than cached: the install path
/// consults this once per package, which is not a hot loop, and a per-process
/// cache would make the e2e suite's env manipulation unreliable.
fn enabled() -> bool {
    !disabled_by(std::env::var("OAM_TARBALL_CACHE").ok().as_deref())
}

/// Whether `value` asks for the cache off. Apart from the environment so it
/// can be tested without one (this crate forbids `unsafe`, so `set_var` is
/// not available, and `dir()` resolves env once per process regardless).
fn disabled_by(value: Option<&str>) -> bool {
    matches!(value, Some("0" | "off" | "false" | "no"))
}

/// The cache directory for tarballs: `<cache dir>/tarballs`, or `None` when
/// no safe cache directory could be established (the cache is then off for
/// the process -- correctness never depends on it).
///
/// Reuses [`crate::transpile_cache::dir`]'s parent rule by asking for the
/// transpile subdir and stepping to its parent, so this module does NOT become
/// a fifth copy of the `OAM_CACHE_DIR` / platform / temp derivation. That
/// derivation is documented as four deliberate copies; a fifth would be the
/// one that drifts.
pub fn dir() -> Option<PathBuf> {
    let transpile = crate::transpile_cache::dir()?;
    Some(transpile.parent()?.join("tarballs"))
}

/// A cache file name for an SRI integrity string, or `None` when it is not
/// usable at all.
///
/// # Why this ENCODES rather than using the integrity verbatim
///
/// A base64 hash contains `/`, and `/` is not a legal character in a file
/// name (it is a path separator). Rejecting such an integrity -- which is
/// what this did at first -- makes the cache a SILENT NO-OP for 176 of the
/// 276 integrities checked into this repo, i.e. for most real packages, which
/// defeats the whole point of the cache. So the unsafe bytes are
/// percent-encoded instead: `/` becomes `%2F`, `?` becomes `%3F`, a space
/// becomes `%20`, and so on. The encoding is INJECTIVE (it escapes `%` itself
/// as `%25`, and none of `%`, uppercase hex digits pair up ambiguously), so
/// two different integrities never map to one file name.
///
/// The name is therefore a filename-safe ENCODING of the content address, not
/// the address itself. That is still enough for what the cache needs: a read
/// re-hashes the bytes against the integrity STRING the caller passed, never
/// against the file name, so the name only has to be a deterministic,
/// collision-free index.
fn file_name_for(integrity: &str) -> Option<String> {
    let trimmed = integrity.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return None;
    }
    let mut out = String::with_capacity(trimmed.len() + 8);
    for byte in trimmed.bytes() {
        match byte {
            // The characters an SRI string uses, all legal in a file name on
            // both platforms: the base64 standard AND url-safe alphabets (`+`,
            // `-`, `_`; `/` is encoded below), and the `=` padding. `.` is
            // deliberately NOT here even though a file name allows it: the
            // orphan sweep recognises its temp siblings by a `.tmp-` marker,
            // so keeping `.` out of every encoded name means no cache entry
            // can ever look like one.
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'=' | b'+' => {
                out.push(byte as char);
            }
            // Everything else -- `/` above all -- is percent-encoded. `\`, NUL,
            // `:` and `.` land here too, so a hostile integrity cannot address
            // a path outside the cache or masquerade as a temp file.
            _ => {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    Some(out)
}

/// Uppercase hex digits, for [`file_name_for`]'s percent-encoding.
const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// The cache directory the INSTALL path should use for this process, or `None`
/// when the cache is not available to it -- switched off
/// (`OAM_TARBALL_CACHE=0|off|false|no`), or no safe directory could be
/// established. This is what a caller resolves ONCE per install and passes to
/// [`get_in`] / [`put_in`].
///
/// The switch and the location are one question for a caller ("is there a
/// cache to consult?") but two answers here, and the directory is an ARGUMENT
/// to the two helpers rather than something they resolve themselves. That is
/// what makes the read/write path testable: this crate forbids `unsafe`, so a
/// test cannot set the environment variable that [`dir`] resolves, and a test
/// that consulted the developer's own cache would be neither isolated nor
/// reproducible.
pub fn active_dir() -> Option<PathBuf> {
    if !enabled() {
        return None;
    }
    dir()
}

/// Reads a cached tarball for `integrity` from `dir`, re-verifying it against
/// `verify` before returning it. The returned bytes have ALREADY passed
/// `verify`, so the caller must not hash them again.
///
/// `verify` is the caller's integrity check (in the installer,
/// `install::verify_integrity`), so this module stores bytes and nothing more.
///
/// A miss -- no entry, an unreadable entry, or one whose bytes no longer hash
/// to their name -- returns `None` and, when the entry EXISTED but failed,
/// removes it so the next run does not read it again. Every filesystem failure
/// is a silent miss: the fallback (download) is always correct, which is the
/// rule the transpile cache states too.
pub(crate) fn get_in(
    dir: &Path,
    integrity: &str,
    verify: impl Fn(&[u8], &str) -> Result<(), String>,
) -> Option<Vec<u8>> {
    let name = file_name_for(integrity)?;
    let path = dir.join(&name);
    let data = match std::fs::read(&path) {
        Ok(data) => data,
        Err(_) => return None,
    };
    match verify(&data, integrity) {
        Ok(()) => Some(data),
        Err(_) => {
            // Poisoned or corrupted: drop it so the next run re-downloads
            // rather than re-reading the same bad bytes.
            let _ = std::fs::remove_file(&path);
            None
        }
    }
}

/// Whether `dir` holds an entry for `integrity`, by file name alone: a stat,
/// no read and no hashing. For the installer's prefetch pre-check, which only
/// needs to know whether the serial path would hit the cache (a corrupt entry
/// is still caught there, by [`get_in`]'s verify).
pub(crate) fn has_in(dir: &Path, integrity: &str) -> bool {
    file_name_for(integrity).is_some_and(|name| dir.join(name).is_file())
}

/// Stores `data` under `integrity` in `dir`, for a later [`get_in`],
/// verifying it against `verify` first.
///
/// Best-effort by design: any failure (an unwritable directory, a `verify`
/// that rejects the bytes) leaves no entry and returns without an error,
/// because the caller has already extracted the package successfully and a
/// cache miss only costs a future download.
///
/// The bytes are verified BEFORE they are stored, so a registry that served
/// something other than the integrity it promised never lands in the cache
/// under a name it does not match. A caller that has ALREADY verified the
/// bytes (the installer's download path) calls [`put_verified`] directly and
/// saves the second hash.
///
/// Since the installer moved to verify-once + `put_verified`, nothing outside
/// tests calls this; it stays as the module's safe-by-default store (a future
/// caller that has not hashed its bytes yet should use this, not
/// `put_verified`).
#[allow(dead_code)]
pub(crate) fn put_in(
    dir: &Path,
    integrity: &str,
    data: &[u8],
    verify: impl Fn(&[u8], &str) -> Result<(), String>,
) {
    if verify(data, integrity).is_err() {
        return;
    }
    put_verified(dir, integrity, data);
}

/// Stores `data`, which the CALLER has already verified against `integrity`,
/// under `integrity` in `dir` for a later [`get_in`].
///
/// Best-effort by design: any filesystem failure leaves no entry and returns
/// without an error, because the caller has already extracted the package
/// successfully and a cache miss only costs a future download. This function
/// does NOT hash the bytes: it is only safe for bytes already checked against
/// `integrity` (which is what [`put_in`] does before calling it).
pub(crate) fn put_verified(dir: &Path, integrity: &str, data: &[u8]) {
    let Some(name) = file_name_for(integrity) else {
        return;
    };
    if own_files::create_dir_all(dir, Audience::Kept).is_err() {
        return;
    }
    // Write through a temp file then rename, so a reader never sees a partial
    // entry under a real name (a same-directory rename is atomic on both
    // platforms). The temp name is UNIQUE PER WRITER -- pid + a process-local
    // counter -- not just `<name>.tmp`: two `oam install` processes can fetch
    // the same package at the same time (one machine, two projects), and
    // `own_files::write` truncates rather than creating exclusively, so a
    // shared temp name would let them interleave and publish a torn entry.
    // The transpile cache makes the same argument for its temp names.
    let temp_path = dir.join(tmp_name(&name));
    if own_files::write(&temp_path, data, Audience::Kept).is_err() {
        let _ = std::fs::remove_file(&temp_path);
        return;
    }
    if std::fs::rename(&temp_path, dir.join(&name)).is_err() {
        let _ = std::fs::remove_file(&temp_path);
        return;
    }
    sweep_orphans(dir);
}

/// A temp sibling name, unique within this process (the counter) and across
/// processes (the pid). `sweep_orphans` recognises it by the `.tmp-` marker in
/// the name -- not by an extension, since the suffix after the last dot is
/// `tmp-<pid>-<seq>`.
fn tmp_name(name: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    format!(
        "{name}.tmp-{}-{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// Removes leftover `.tmp-<pid>-<seq>` files an interrupted store left behind.
///
/// Runs at most ONCE PER PROCESS. A `put` happens once per package, and a
/// `read_dir` of a cache with N entries costs O(N) -- swept on every put that
/// would be O(N) per package, i.e. quadratic over an install. Once per process
/// is enough: orphans only appear when a store is interrupted, and the process
/// that just started is the one that would have to clean them up. A fresh
/// `.tmp-<pid>-<seq>` (a concurrent store in another process) is left alone by
/// the age check anyway.
fn sweep_orphans(dir: &Path) {
    use std::sync::OnceLock;
    static SWEPT: OnceLock<()> = OnceLock::new();
    if SWEPT.set(()).is_err() {
        return; // another put already swept this process
    }
    const ORPHAN_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        // A temp name is `<encoded-integrity>.tmp-<pid>-<seq>`: the marker is
        // `.tmp-` IN the name, not an extension (the suffix after the last dot
        // is `tmp-<pid>-<seq>`, which is why an extension test would miss it).
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.contains(".tmp-") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age > ORPHAN_AGE {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Number of cached tarballs and their total bytes, for `oam cache info`.
/// `None` when there is no cache directory.
pub fn stats() -> Option<(usize, u64)> {
    stats_in(&dir()?)
}

/// [`stats`] against an explicit directory, so the counting is testable
/// without the environment (`dir()` resolves once per process from env vars,
/// and this crate cannot `set_var`). `None` when the directory cannot be read
/// -- which is how "no tarball cache here yet" reaches the caller. Every real
/// caller goes through [`stats`].
fn stats_in(dir: &Path) -> Option<(usize, u64)> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut count = 0usize;
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        // Temp siblings are not cache entries: `.tmp-` in the name, not an
        // extension (see `sweep_orphans`).
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.contains(".tmp-"))
        {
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

/// Removes the whole tarball cache directory (`oam cache clean`). A missing
/// directory is success. Returns the directory removed, when there was one.
pub fn clean() -> std::io::Result<Option<PathBuf>> {
    let Some(dir) = dir() else {
        return Ok(None);
    };
    Ok(Some(clean_in(&dir)?))
}

/// [`clean`] against an explicit directory, so the removal is testable
/// without the environment. The directory is returned either way: `oam cache
/// clean` reports what it removed, and a directory that was never there is
/// still what the command covered.
fn clean_in(dir: &Path) -> std::io::Result<PathBuf> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(dir.to_path_buf()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(dir.to_path_buf()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha512};

    /// A trivial `verify` standing in for the installer's: sha512 must match.
    fn sha512_integrity(data: &[u8]) -> String {
        use base64::Engine as _;
        format!(
            "sha512-{}",
            base64::engine::general_purpose::STANDARD.encode(Sha512::digest(data))
        )
    }

    fn verify(data: &[u8], integrity: &str) -> Result<(), String> {
        let expected = integrity.strip_prefix("sha512-").ok_or("bad prefix")?;
        use base64::Engine as _;
        let expected = base64::engine::general_purpose::STANDARD
            .decode(expected)
            .map_err(|e| e.to_string())?;
        if Sha512::digest(data).to_vec() == expected {
            Ok(())
        } else {
            Err("integrity mismatch".to_owned())
        }
    }

    /// A tarball survives a put/get round trip, and the file name is the
    /// integrity -- the cache is content-addressed, so its name IS its proof.
    #[test]
    fn a_stored_tarball_round_trips() {
        let dir = test_dir("round-trip");
        let data = b"pretend this is a gzipped tarball";
        let integrity = sha512_integrity(data);

        assert!(
            get_in(&dir, &integrity, verify).is_none(),
            "nothing is cached before a store"
        );

        put_in(&dir, &integrity, data, verify);
        let got = get_in(&dir, &integrity, verify).expect("the entry is cached");
        assert_eq!(got, data);
        assert!(
            dir.join(file_name_for(&integrity).unwrap()).is_file(),
            "the cached file is named for its integrity"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A corrupted entry is a MISS and is removed, never served. This is the
    /// property that matters: the cache is a shared, cross-run location, so a
    /// read must not trust the name.
    #[test]
    fn a_corrupted_entry_is_a_miss_and_is_deleted() {
        let dir = test_dir("corrupt");
        std::fs::create_dir_all(&dir).unwrap();

        let data = b"the genuine bytes";
        let integrity = sha512_integrity(data);
        let path = dir.join(file_name_for(&integrity).unwrap());
        // The RIGHT name with the WRONG bytes: what a tamperer or a truncated
        // write produces.
        std::fs::write(&path, b"tampered bytes").unwrap();

        assert!(
            get_in(&dir, &integrity, verify).is_none(),
            "bytes that do not hash to their name are not served"
        );
        assert!(!path.exists(), "and the bad entry is removed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A put whose bytes do not match the integrity stores nothing, so a
    /// registry that served the wrong tarball cannot poison the cache.
    #[test]
    fn a_store_that_fails_verification_is_not_written() {
        let dir = test_dir("bad-store");
        let integrity = sha512_integrity(b"what the lockfile names");
        put_in(&dir, &integrity, b"something else entirely", verify);

        assert!(
            get_in(&dir, &integrity, verify).is_none(),
            "the mis-served bytes must not be cached"
        );
        assert!(
            std::fs::read_dir(&dir)
                .map(|d| d.flatten().count())
                .unwrap_or(0)
                == 0,
            "and no file was left behind"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each cache operation hashes the bytes EXACTLY ONCE: `put_in` verifies
    /// before storing, `get_in` verifies the bytes it returns. A caller that
    /// trusts `get_in`'s result (and stores through `put_verified` after its
    /// own check) therefore pays one hash per install path, not two.
    #[test]
    fn put_in_and_get_in_each_verify_exactly_once() {
        use std::cell::Cell;

        let dir = test_dir("verify-count");
        let data = b"counted bytes";
        let integrity = sha512_integrity(data);
        let calls = Cell::new(0usize);
        let counting = |data: &[u8], integrity: &str| {
            calls.set(calls.get() + 1);
            verify(data, integrity)
        };

        put_in(&dir, &integrity, data, counting);
        assert_eq!(calls.get(), 1, "put_in verifies once before storing");

        let got = get_in(&dir, &integrity, counting).expect("stored by put_in");
        assert_eq!(got, data);
        assert_eq!(calls.get(), 2, "get_in verifies once on the hit");

        // put_verified does not hash: the caller already did.
        calls.set(0);
        put_verified(&dir, &integrity, data);
        assert_eq!(calls.get(), 0, "put_verified stores without verifying");

        // A failing verify on get_in still counts once and is a miss.
        let got = get_in(&dir, &integrity, |data, integrity| {
            counting(data, integrity)?;
            Err("no".to_owned())
        });
        assert!(got.is_none());
        assert_eq!(calls.get(), 1, "a failing get_in still verifies once");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file name that would escape the directory is refused, so a hostile
    /// `integrity` in a lockfile cannot address a path outside the cache.
    #[test]
    fn a_traversal_name_is_refused() {
        // A legal base64 integrity is encoded, not rejected: 176 of the 276
        // integrities in this repo contain `/`, so rejecting it would make the
        // cache a no-op for most real packages.
        let with_slash = "sha512-XI5MPzVNApjAyhQzphX8BkmKsKUxD4LdyK24iZeQGinBN9yTQT3bFlCBy/aVx2HrNcqQGsdot8ghrjyrvMCoEA==";
        let encoded = file_name_for(with_slash).expect("a base64 integrity is storable");
        assert!(
            !encoded.contains('/'),
            "the `/` must not survive into the file name: {encoded}"
        );
        assert!(
            encoded.contains("%2F"),
            "and it is the `/` that is encoded: {encoded}"
        );

        // Hostile shapes cannot escape the directory: their separators encode
        // away rather than being refused, so the name is always one path
        // component.
        for hostile in ["../../etc/passwd", "a/b", "CON", "NUL", "sha512:deadbeef"] {
            let name = file_name_for(hostile).unwrap_or_default();
            assert!(
                !name.contains('/')
                    && !name.contains('\\')
                    && !name.contains("\0")
                    && !name.contains(':'),
                "{hostile:?} must encode to one safe component, got {name:?}"
            );
        }
        // The two names that ARE directory entries, not files, encode away
        // rather than staying legal.
        assert_eq!(file_name_for(".").as_deref(), Some("%2E"));
        assert_eq!(file_name_for("..").as_deref(), Some("%2E%2E"));
        assert!(file_name_for("").is_none());
        assert!(file_name_for(&"x".repeat(300)).is_none());
    }

    /// The encoding is INJECTIVE, so two different integrities never share a
    /// cache file (which would serve one package's bytes for another's).
    #[test]
    fn the_encoding_is_collision_free() {
        use std::collections::BTreeSet;
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for integrity in [
            "sha512-abc/def==",
            "sha512-abc%2Fdef==", // a literal `%2F` must NOT collide with a `/`
            "sha512-abc%2fdef==", // nor with lowercase hex
            "sha512-abc def==",
            "sha512-abc?def==",
            "sha512-abcdef==",
        ] {
            let name = file_name_for(integrity).expect("storable");
            assert!(
                seen.insert(name.clone()),
                "{integrity:?} collided on {name:?}"
            );
        }
    }

    /// `OAM_TARBALL_CACHE=0|off|false|no` asks for the cache off.
    #[test]
    fn the_switch_disables_the_cache() {
        for value in ["0", "off", "false", "no"] {
            assert!(disabled_by(Some(value)), "{value} disables it");
        }
        assert!(!disabled_by(None));
        assert!(!disabled_by(Some("1")));
    }

    /// `stats_in` counts the cache ENTRIES and their bytes, and nothing else:
    /// a temp sibling an interrupted store left behind is not an entry, and a
    /// directory that is not there is `None` rather than a zero count (what
    /// `oam cache info` prints nothing for).
    ///
    /// Counted through `stats_in` because `stats` resolves its directory from
    /// the environment once per process, which a test in this crate cannot
    /// set -- and a count taken from the host's real cache would be neither
    /// deterministic nor attributable to the entries this test stored.
    #[test]
    fn stats_counts_entries_and_bytes() {
        let dir = test_dir("stats");
        let first = b"the first cached tarball";
        let second = b"and the second one";
        put_in(&dir, &sha512_integrity(first), first, verify);
        put_in(&dir, &sha512_integrity(second), second, verify);
        // An orphan a killed store would leave: same directory, not an entry.
        std::fs::write(dir.join("integrity.tmp-4242-0"), b"half written").unwrap();

        assert_eq!(
            stats_in(&dir),
            Some((2, (first.len() + second.len()) as u64)),
            "two entries, and the temp sibling is not one of them"
        );

        // A cache directory that was never created reports nothing, not a
        // count of zero: the caller distinguishes "no cache here" from
        // "an empty cache" with `None`.
        let missing = dir.join("never-created");
        assert_eq!(stats_in(&missing), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `clean_in` removes the whole directory and reports it -- and a
    /// directory that was never there is a SUCCESS, not an error.
    ///
    /// `oam cache clean` is safe to run at any time precisely because the
    /// cache is a pure accelerator, so "there was nothing to remove" must not
    /// be a failure the CLI turns into a non-zero exit, and it must still
    /// report the path it covered.
    #[test]
    fn clean_removes_the_directory() {
        let dir = test_dir("clean");
        let data = b"a cached tarball";
        put_in(&dir, &sha512_integrity(data), data, verify);
        assert!(dir.is_dir(), "the store created the directory");

        assert_eq!(
            clean_in(&dir).expect("removing it succeeds"),
            dir,
            "the caller is told which directory it cleaned"
        );
        assert!(!dir.exists(), "and it is gone");

        // Running it again, on a directory that no longer exists.
        assert_eq!(
            clean_in(&dir).expect("a missing directory is not a failure"),
            dir
        );
    }

    /// `put_verified` with an UNUSABLE integrity (one `file_name_for` refuses)
    /// stores nothing: no file lands in the directory.
    #[test]
    fn put_verified_with_an_unusable_integrity_stores_nothing() {
        let dir = test_dir("unusable-integrity");
        // `not-an-integrity` is a legal file name, so it IS storable -- the
        // unusable shapes are the ones `file_name_for` returns None for: the
        // empty string, and whitespace-only or over-length strings.
        for integrity in ["", "   ", &"x".repeat(300)] {
            put_verified(&dir, integrity, b"bytes that must not land");
            let files: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .map(|e| e.file_name())
                .collect();
            assert!(
                files.is_empty(),
                "unusable integrity {integrity:?} must store nothing, found {files:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fresh temp dir per test, removed by the caller.
    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oam-tarball-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
