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
    let renamed = written.and_then(|()| fs::rename(&temp_path, path));
    if let Err(error) = renamed {
        // The original error is the one worth reporting; a temporary that
        // cannot be removed either has nothing better to say.
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    sync_dir(dir);
    Ok(())
}

/// Creates a new, empty file next to the target. `create_new` makes the
/// creation exclusive, so two writers can never share a temporary.
fn create_temp(dir: &Path, file_name: &str) -> io::Result<(PathBuf, File)> {
    let pid = std::process::id();
    let mut last_error = None;
    for _ in 0..NAME_ATTEMPTS {
        let serial = COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = dir.join(format!(".{file_name}.oam-{pid}-{serial}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => return Ok((temp_path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last_error = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("no temporary file name was available")))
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
