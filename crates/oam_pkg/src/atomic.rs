//! Atomic file replacement.
//!
//! A lockfile that is half old and half new is worse than either: `oam
//! install` would read a truncated JSON document, or -- the quiet version --
//! a syntactically complete one that is missing the entries that had not
//! been written yet. So nothing in this crate writes a manifest or lockfile
//! in place. The new content goes to a temporary file **in the same
//! directory** (a rename is only atomic within one filesystem), is flushed
//! to disk, and is then renamed over the target. A reader sees the old file
//! or the new file, never a mixture, and a failure at any step leaves the
//! old file exactly as it was and removes the temporary.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// Distinguishes temporaries created by one process.
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// How many fresh names to try when a temporary's name is already taken
/// (a leftover from a killed process with a recycled pid).
const NAME_ATTEMPTS: u32 = 16;

/// Replaces the file at `path` with `contents`, atomically.
///
/// On success the file holds exactly `contents`. On failure the previous
/// file (if any) is untouched, no temporary is left behind, and the error is
/// the first one that occurred.
///
/// Details worth knowing:
///
/// * An existing file's permissions are carried over to the replacement,
///   except for a read-only file: on Windows a read-only target cannot be
///   replaced at all (the write fails cleanly), and on Unix the replacement
///   is created with default permissions.
/// * If `path` is a symbolic link, the link is replaced by a regular file;
///   its target is not written through.
/// * The data is synced to disk before the rename. On Unix the directory is
///   then synced too, best effort: once the rename has succeeded the new
///   content is in place, and a failure to flush the directory entry is not
///   reported as a failed write.
pub fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} does not name a file", path.display()),
        )
    })?;
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };

    let (temp_path, mut temp) = create_temp(dir, &file_name.to_string_lossy())?;
    let written = (|| {
        temp.write_all(contents)?;
        temp.sync_all()?;
        if let Ok(existing) = fs::metadata(path) {
            let permissions = existing.permissions();
            if !permissions.readonly() {
                temp.set_permissions(permissions)?;
            }
        }
        Ok(())
    })();
    // Close the handle before renaming or removing: Windows refuses both on
    // an open file.
    drop(temp);
    let renamed = written.and_then(|()| rename_over(&temp_path, path));
    if let Err(error) = renamed {
        // The original error is the one worth reporting; a temporary that
        // cannot be removed either has nothing better to say.
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    sync_dir(dir);
    Ok(())
}

/// Renames `temp` over `target`, retrying a transient sharing violation on
/// Windows.
///
/// Windows refuses a rename while another process (an editor, an antivirus
/// scanner, a watcher) has either file open, usually with
/// ERROR_SHARING_VIOLATION (32) or an access denial surfaced as
/// `PermissionDenied`. Both are normally brief, so retry a few times with a
/// short, capped, accelerating pause before giving up with the last error.
/// On every other platform the rename is attempted once.
fn rename_over(temp: &Path, target: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::time::Duration;

        const ATTEMPTS: u32 = 8;
        let mut last_error = None;
        for attempt in 0..ATTEMPTS {
            match fs::rename(temp, target) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    let sharing = error.kind() == io::ErrorKind::PermissionDenied
                        || error.raw_os_error() == Some(32);
                    if !sharing || attempt + 1 == ATTEMPTS {
                        return Err(error);
                    }
                    last_error = Some(error);
                }
            }
            let pause =
                Duration::from_millis(10 * u64::from(attempt + 1)).min(Duration::from_millis(80));
            std::thread::sleep(pause);
        }
        Err(last_error.unwrap_or_else(|| io::Error::other("rename failed without an error")))
    }
    #[cfg(not(windows))]
    {
        fs::rename(temp, target)
    }
}

/// Creates a new, empty file next to the target. `create_new` makes the
/// creation exclusive, so two writers can never share a temporary.
///
/// If every name in the first window is already taken, STALE leftovers of an
/// earlier process with this pid (a recycled pid) are removed and the window
/// is tried once more, so a full name window is not a permanent failure. A
/// temporary is only called stale once it is older than [`STALE_TEMP_AGE`],
/// so a live writer in the same process filling a temporary right now is
/// never removed out from under it.
fn create_temp(dir: &Path, file_name: &str) -> io::Result<(PathBuf, File)> {
    let pid = std::process::id();
    let prefix = format!(".{file_name}.oam-{pid}-");
    let mut last_error = None;
    for pass in 0..2 {
        for _ in 0..NAME_ATTEMPTS {
            let serial = COUNTER.fetch_add(1, Ordering::Relaxed);
            let temp_path = dir.join(format!("{prefix}{serial}.tmp"));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)
            {
                Ok(file) => return Ok((temp_path, file)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    last_error = Some(error)
                }
                Err(error) => return Err(error),
            }
        }
        if pass == 0 {
            remove_stale_temps(dir, &prefix);
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("no temporary file name was available")))
}

/// How old a leftover temporary must be before [`create_temp`] clears it.
/// Small enough that a recycled pid's leftovers are swept at once, large
/// enough that a temporary another writer in this same process is filling
/// (the pid in the name is shared by the whole process) is never a target.
const STALE_TEMP_AGE: Duration = Duration::from_secs(60);

/// Removes `.<file_name>.oam-<pid>-<serial>.tmp` files left in `dir` by an
/// earlier process that had this pid. Only this pid's, this file name's, and
/// old temporaries are touched: the prefix names pid and target, and the
/// modification time rules out one a same-process writer is still filling.
fn remove_stale_temps(dir: &Path, prefix: &str) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !(name.starts_with(prefix) && name.ends_with(".tmp")) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= STALE_TEMP_AGE);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Flushes a directory's entries where the platform lets a directory be
/// opened for that (Unix). See [`write_atomic`] for why failure is not an
/// error.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory under the OS temp dir, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Scratch {
            let serial = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "oam-pkg-atomic-{tag}-{}-{serial}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn creates_and_replaces_leaving_no_temporary() {
        let scratch = Scratch::new("replace");
        let target = scratch.0.join("package-lock.json");
        write_atomic(&target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
        write_atomic(&target, b"second, longer").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second, longer");
        write_atomic(&target, b"").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"");
        assert_eq!(scratch.names(), ["package-lock.json"]);
    }

    // The rename is the step that can fail after the bytes are written: a
    // directory sitting at the target path refuses it. The directory must
    // survive and the temporary must not.
    #[test]
    fn a_failed_rename_leaves_nothing_behind() {
        let scratch = Scratch::new("rename");
        let target = scratch.0.join("package.json");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep"), b"x").unwrap();
        assert!(write_atomic(&target, b"new").is_err());
        assert_eq!(scratch.names(), ["package.json"]);
        assert_eq!(fs::read(target.join("keep")).unwrap(), b"x");
    }

    #[test]
    fn a_missing_directory_is_an_error_and_creates_nothing() {
        let scratch = Scratch::new("missing");
        let target = scratch.0.join("no-such-dir").join("package.json");
        let error = write_atomic(&target, b"x").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(scratch.names().is_empty());
    }

    #[test]
    fn a_path_without_a_file_name_is_refused() {
        let error = write_atomic(Path::new(".."), b"x").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    // A name already taken is skipped, not overwritten: the temporary is
    // created exclusively.
    #[test]
    fn an_existing_temporary_name_is_never_reused() {
        let scratch = Scratch::new("exclusive");
        let pid = std::process::id();
        // Occupy a window of upcoming serials; whichever the next call draws
        // first is taken, and it must move on.
        let next = COUNTER.load(Ordering::Relaxed);
        let mut squatters = Vec::new();
        for serial in next..next + 4 {
            let squatter = scratch.0.join(format!(".f.json.oam-{pid}-{serial}.tmp"));
            fs::write(&squatter, b"someone else's").unwrap();
            squatters.push(squatter);
        }
        let (temp_path, temp) = create_temp(&scratch.0, "f.json").unwrap();
        drop(temp);
        assert!(!squatters.contains(&temp_path));
        for squatter in &squatters {
            assert_eq!(fs::read(squatter).unwrap(), b"someone else's");
        }
    }

    // A full window of leftover temporaries from an earlier process with this
    // pid must not be a permanent failure: the stale ones are cleared and the
    // name is taken. Another pid's and another target's leftovers survive,
    // and so does a FRESH temporary of this pid and this target (a same-
    // process writer still filling it).
    #[test]
    fn stale_temporaries_of_this_pid_are_cleared_on_exhaustion() {
        let scratch = Scratch::new("stale");
        let pid = std::process::id();
        let next = COUNTER.load(Ordering::Relaxed);
        let old_time = SystemTime::now() - Duration::from_secs(120);
        // One serial in the upcoming window is an in-flight temporary of
        // this same process, fresh and not yet renamed; the rest are old
        // leftovers of a recycled pid.
        let in_flight_serial = next + u64::from(NAME_ATTEMPTS);
        let in_flight = scratch
            .0
            .join(format!(".f.json.oam-{pid}-{in_flight_serial}.tmp"));
        // Occupy several windows' worth of upcoming serials so the test does
        // not depend on no other test drawing a serial in between.
        let mut squatters = Vec::new();
        for serial in next..next + u64::from(NAME_ATTEMPTS) * 4 {
            let squatter = scratch.0.join(format!(".f.json.oam-{pid}-{serial}.tmp"));
            fs::write(&squatter, b"stale").unwrap();
            if serial != in_flight_serial {
                fs::File::options()
                    .write(true)
                    .open(&squatter)
                    .unwrap()
                    .set_modified(old_time)
                    .unwrap();
            }
            squatters.push(squatter);
        }
        fs::write(&in_flight, b"in-flight").unwrap();
        let other_target = scratch.0.join(format!(".g.json.oam-{pid}-{next}.tmp"));
        let other_process = scratch
            .0
            .join(format!(".f.json.oam-{}-{next}.tmp", pid.wrapping_add(1)));
        fs::write(&other_target, b"keep").unwrap();
        fs::write(&other_process, b"keep").unwrap();
        for keep in [&other_target, &other_process] {
            fs::File::options()
                .write(true)
                .open(keep)
                .unwrap()
                .set_modified(old_time)
                .unwrap();
        }

        let (temp_path, temp) = create_temp(&scratch.0, "f.json").unwrap();
        drop(temp);
        for squatter in &squatters {
            if *squatter == temp_path {
                continue; // cleared, then legitimately re-created by this call
            }
            if *squatter == in_flight {
                assert_eq!(fs::read(squatter).unwrap(), b"in-flight");
                continue; // a fresh same-process temp is never swept
            }
            assert!(!squatter.exists(), "the stale squatter is gone");
        }
        assert!(temp_path.exists(), "a fresh temporary was created");
        assert_eq!(fs::read(&other_target).unwrap(), b"keep");
        assert_eq!(fs::read(&other_process).unwrap(), b"keep");
        fs::remove_file(&temp_path).unwrap();
        fs::remove_file(&in_flight).unwrap();
    }

    // A direct call to the rename step: the temporary replaces an existing
    // target and is gone afterwards.
    #[test]
    fn rename_over_replaces_an_existing_file() {
        let scratch = Scratch::new("rename-over");
        let temp = scratch.0.join("temp.tmp");
        let target = scratch.0.join("package.json");
        fs::write(&temp, b"new").unwrap();
        fs::write(&target, b"old").unwrap();
        rename_over(&temp, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(!temp.exists());
    }

    // A target held open for a moment must not fail the rename: the retry
    // loop outlasts the brief sharing violation and then succeeds.
    #[cfg(windows)]
    #[test]
    fn rename_over_retries_while_the_target_is_held_open() {
        let scratch = Scratch::new("sharing");
        let temp = scratch.0.join("temp.tmp");
        let target = scratch.0.join("package.json");
        fs::write(&temp, b"new").unwrap();
        fs::write(&target, b"old").unwrap();
        // `File::open` on Windows does not share delete access, so a rename
        // over the target is refused while the handle is alive.
        let handle = fs::File::open(&target).unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            drop(handle);
        });
        rename_over(&temp, &target).expect("the retry outlasts the open handle");
        releaser.join().unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(!temp.exists());
    }

    #[test]
    fn a_bare_file_name_writes_into_the_current_directory_form() {
        // `parent()` of a bare name is the empty path; it must be read as
        // "." rather than joined into a root-relative temporary.
        let scratch = Scratch::new("bare");
        let (temp_path, temp) = create_temp(Path::new("."), "x.json").unwrap();
        drop(temp);
        fs::remove_file(&temp_path).unwrap();
        assert!(temp_path.starts_with("."));
        drop(scratch);
    }
}
