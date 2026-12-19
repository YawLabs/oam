//! Path finalization for resolved modules + file: URL conversion.
//!
//! Node resolves every module to its REAL path (`fs.realpath`) before using
//! it as the module's identity (`--preserve-symlinks` off is the default).
//! That is what makes pnpm-style layouts work: `node_modules/pkg-a` is a
//! symlink (junction on Windows) into `.pnpm/pkg-a@1/node_modules/pkg-a`,
//! and pkg-a's own dependency walk must start from the REAL location — where
//! `.pnpm/pkg-a@1/node_modules/pkg-b` is a sibling — not from the symlink.
//! Keying modules by realpath also gives one identity per file regardless of
//! how many links point at it (Node semantics).

use std::path::{Path, PathBuf};

/// Finalize a successful resolution: realpath the file so the module's
/// identity (cache key, referrer for its own imports, `__filename`,
/// `import.meta.url`) is the real location. Virtual modules (`node:` /
/// `oam:`) pass through. A canonicalize failure falls back to the probed
/// path — the file was just confirmed to exist, so failures here are
/// transient races, not resolution errors.
///
/// Through the thread's default resolver's realpath memo: the same files
/// resolve many times per run (ESM imports, CJS require, facade loads).
pub(crate) fn finalize_resolved(path: PathBuf) -> PathBuf {
    if is_virtual(&path) {
        return path;
    }
    crate::resolver::default_resolver()
        .canonicalize(&path)
        .unwrap_or(path)
}

/// `fs::canonicalize(path)` with the Windows verbatim prefix stripped, or
/// `None` when the path cannot be canonicalized. The uncached primitive
/// behind the resolver's realpath memo.
pub(crate) fn canonicalize_stripped(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok().map(strip_verbatim)
}

/// The path node's module loader stats for the absolute candidate `path`:
/// on Windows node's `internalModuleStat` and `fs` calls go through
/// `ToNamespacedPath`, so `C:\app\mod.js.` is looked up as
/// `\\?\C:\app\mod.js.` -- a name with its trailing dot -- and `C:\app\NUL`
/// as a file named `NUL`, not the device. Without that prefix Win32 path
/// normalisation finds `mod.js` and the NUL device, and
/// `require("./mod.js.")` loaded `mod.js` where node fails
/// `MODULE_NOT_FOUND`.
///
/// For a drive-absolute (`C:\...`) or UNC (`\\srv\sh\...`) path this is the
/// path resolved lexically (`.` dropped, `..` popped, `/` read as `\`, a
/// trailing separator dropped) and prefixed `\\?\` or `\\?\UNC\`, which is
/// what `oam_core::fs_os_path` computes for an absolute path (a test in
/// oam_engine, which depends on both crates, holds them to the same table).
/// Every resolver candidate is absolute -- joined onto the referrer's
/// directory -- so the cwd never enters. Any other path (already `\\?\` or
/// `\\.\`, drive-relative, rooted) is returned as given, as is every path
/// off Windows.
pub fn fs_os_path(path: &Path) -> std::borrow::Cow<'_, Path> {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut components = path.components().peekable();
        let Some(Component::Prefix(prefix)) = components.next() else {
            return std::borrow::Cow::Borrowed(path);
        };
        let mut out = match prefix.kind() {
            Prefix::Disk(drive) => {
                if components.peek() != Some(&Component::RootDir) {
                    return std::borrow::Cow::Borrowed(path);
                }
                format!(r"\\?\{}:", char::from(drive))
            }
            // `//?/` and `//./` parse as a UNC prefix with server `?` or
            // `.`, but they are the device namespaces: as given.
            Prefix::UNC(server, _) if server == "?" || server == "." => {
                return std::borrow::Cow::Borrowed(path);
            }
            Prefix::UNC(server, share) => format!(
                r"\\?\UNC\{}\{}",
                server.to_string_lossy(),
                share.to_string_lossy()
            ),
            _ => return std::borrow::Cow::Borrowed(path),
        };
        let mut parts: Vec<std::borrow::Cow<'_, str>> = Vec::new();
        for component in components {
            match component {
                Component::Normal(name) => parts.push(name.to_string_lossy()),
                Component::ParentDir => {
                    parts.pop();
                }
                Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            }
        }
        out.push('\\');
        out.push_str(&parts.join("\\"));
        std::borrow::Cow::Owned(PathBuf::from(out))
    }
    #[cfg(not(windows))]
    std::borrow::Cow::Borrowed(path)
}

/// `Path::is_file` on the path node stats for `path` ([`fs_os_path`]).
pub(crate) fn is_file(path: &Path) -> bool {
    fs_os_path(path).is_file()
}

/// `Path::is_dir` on the path node stats for `path` ([`fs_os_path`]).
pub(crate) fn is_dir(path: &Path) -> bool {
    fs_os_path(path).is_dir()
}

pub(crate) fn is_virtual(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|s| s.starts_with("node:") || s.starts_with("oam:"))
}

/// `std::fs::canonicalize` returns `\\?\`-prefixed verbatim paths on
/// Windows. Those leak into JS-visible strings (`__filename`,
/// `import.meta.url`, error messages) where Node shows plain drive paths,
/// and they break naive string handling in userland. Convert
/// `\\?\C:\x` -> `C:\x` and `\\?\UNC\srv\share\x` -> `\\srv\share\x`.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.as_os_str().to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest.to_string());
        }
        path
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// Convert a `file:` URL string to a filesystem path — Node's
/// `url.fileURLToPath` for the string form the resolver sees. Handles
/// empty / `localhost` hosts, Windows drive letters (`/C:/x`), Windows UNC
/// hosts (`file://server/share`), percent-decoding, and rejects encoded
/// path separators as Node does (`%2F` everywhere, `%5C` on Windows only).
pub(crate) fn file_url_to_path(url: &str) -> Result<PathBuf, String> {
    let rest = url
        .get(..5)
        .filter(|p| p.eq_ignore_ascii_case("file:"))
        .map(|_| &url[5..])
        .ok_or_else(|| "not a file: URL".to_string())?;
    let rest = rest
        .strip_prefix("//")
        .ok_or_else(|| "file: URL must use the file://... form".to_string())?;
    let (host, raw_path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    // Query / fragment are not part of the filesystem path.
    let raw_path = raw_path.split(['?', '#']).next().unwrap_or("");
    if raw_path.is_empty() {
        return Err("file: URL has no path".to_string());
    }
    // Node rejects an encoded `/` everywhere, but an encoded `\` only on
    // Windows: on POSIX a backslash is an ordinary filename character, so
    // `file:///a%5Cb` names the file `a\b` (as `url.fileURLToPath` does).
    let lower = raw_path.to_ascii_lowercase();
    #[cfg(windows)]
    if lower.contains("%2f") || lower.contains("%5c") {
        return Err("file: URL path must not include encoded / or \\ characters".to_string());
    }
    #[cfg(not(windows))]
    if lower.contains("%2f") {
        return Err("file: URL path must not include encoded / characters".to_string());
    }
    let decoded = percent_decode(raw_path)?;
    #[cfg(windows)]
    {
        if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
            // UNC: file://server/share/x -> \\server\share\x
            return Ok(PathBuf::from(format!(
                r"\\{host}{}",
                decoded.replace('/', r"\")
            )));
        }
        // Drive form: /C:/x -> C:/x
        let bytes = decoded.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            return Ok(PathBuf::from(&decoded[1..]));
        }
        Err("file: URL must carry an absolute path (file:///C:/...)".to_string())
    }
    #[cfg(not(windows))]
    {
        if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
            return Err(format!(
                "file: URL host '{host}' must be empty or localhost"
            ));
        }
        Ok(PathBuf::from(decoded))
    }
}

fn percent_decode(s: &str) -> Result<String, String> {
    if !s.contains('%') {
        return Ok(s.to_string());
    }
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let value = bytes
                .get(i + 1..i + 3)
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                .ok_or_else(|| "invalid percent escape in file: URL".to_string())?;
            out.push(value);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "file: URL path is not valid UTF-8".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `path.toNamespacedPath` of each absolute input, measured on node
    /// v22.22.2 (Windows).
    #[cfg(windows)]
    #[test]
    fn os_path_of_an_absolute_path_is_node_namespaced_path() {
        let rows: &[(&str, &str)] = &[
            (r"C:\app\mod.js", r"\\?\C:\app\mod.js"),
            (r"C:\app\mod.js.", r"\\?\C:\app\mod.js."),
            (r"C:\app\mod.js ", r"\\?\C:\app\mod.js "),
            (r"C:\app\NUL", r"\\?\C:\app\NUL"),
            (r"C:\app\.\sub\..\x.js", r"\\?\C:\app\x.js"),
            (r"C:/app/sub/", r"\\?\C:\app\sub"),
            (r"C:\app\\sub", r"\\?\C:\app\sub"),
            (r"C:\", r"\\?\C:\"),
            (r"C:\..\x", r"\\?\C:\x"),
            (r"\\srv\sh\x\..\y.", r"\\?\UNC\srv\sh\y."),
            (r"\\srv\sh\", r"\\?\UNC\srv\sh\"),
        ];
        for (input, node) in rows {
            assert_eq!(
                fs_os_path(Path::new(input)).to_str(),
                Some(*node),
                "fs_os_path({input:?})"
            );
        }
        // Already namespaced, device, drive-relative or rooted: as given.
        for input in [
            r"\\?\C:\x.",
            r"\\.\C:\x",
            "//?/C:/x.",
            "//./C:/x",
            r"C:x",
            r"\x",
            "x",
        ] {
            assert!(
                matches!(fs_os_path(Path::new(input)), std::borrow::Cow::Borrowed(_)),
                "{input:?}"
            );
        }
    }

    /// The point of the namespaced path: a trailing dot names no file.
    #[cfg(windows)]
    #[test]
    fn a_trailing_dot_or_device_name_is_not_a_file() {
        let dir = std::env::temp_dir().join(format!("oam-loader-ns-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("mod.js"), "").unwrap();
        assert!(is_file(&dir.join("mod.js")));
        assert!(!is_file(&dir.join("mod.js.")));
        assert!(!is_file(&dir.join("mod.js ")));
        assert!(!is_file(&dir.join("NUL")));
        assert!(is_dir(&dir.join("sub")));
        assert!(!is_dir(&dir.join("sub.")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn off_windows_the_os_path_is_the_path() {
        let path = Path::new("/app/mod.js.");
        assert!(matches!(fs_os_path(path), std::borrow::Cow::Borrowed(p) if p == path));
    }

    #[test]
    fn rejects_encoded_separators() {
        assert!(file_url_to_path("file:///a%2Fb").is_err());
        assert!(file_url_to_path("file:///a%2fb").is_err());
        // An encoded backslash is a separator only on Windows; on POSIX it
        // is a filename character, as in node's `fileURLToPath`.
        #[cfg(windows)]
        assert!(file_url_to_path("file:///C:/a%5Cb").is_err());
        #[cfg(not(windows))]
        assert_eq!(
            file_url_to_path("file:///a%5Cb").unwrap(),
            PathBuf::from("/a\\b")
        );
    }

    #[test]
    fn decodes_percent_escapes() {
        #[cfg(windows)]
        let (url, expected) = ("file:///C:/a%20dir/b.js", PathBuf::from("C:/a dir/b.js"));
        #[cfg(not(windows))]
        let (url, expected) = ("file:///a%20dir/b.js", PathBuf::from("/a dir/b.js"));
        assert_eq!(file_url_to_path(url).unwrap(), expected);
    }

    #[test]
    fn strips_query_and_fragment() {
        #[cfg(windows)]
        let (url, expected) = ("file:///C:/x.js?v=1#frag", PathBuf::from("C:/x.js"));
        #[cfg(not(windows))]
        let (url, expected) = ("file:///x.js?v=1#frag", PathBuf::from("/x.js"));
        assert_eq!(file_url_to_path(url).unwrap(), expected);
    }

    #[test]
    fn scheme_is_case_insensitive_and_non_file_rejected() {
        #[cfg(windows)]
        assert_eq!(
            file_url_to_path("FILE:///C:/x.js").unwrap(),
            PathBuf::from("C:/x.js")
        );
        #[cfg(not(windows))]
        assert_eq!(
            file_url_to_path("FILE:///x.js").unwrap(),
            PathBuf::from("/x.js")
        );
        assert!(file_url_to_path("https://example.com/x.js").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_unc_host_maps_to_unc_path() {
        assert_eq!(
            file_url_to_path("file://server/share/x.js").unwrap(),
            PathBuf::from(r"\\server\share\x.js")
        );
    }

    #[cfg(unix)]
    #[test]
    fn realpath_resolves_symlinked_package_identity() {
        // temp_dir + pid, matching the fixture idiom in npm.rs (no tempfile
        // dep); the symlink is re-created fresh in case of a prior run.
        let dir = std::env::temp_dir().join(format!("oam-pathutil-{}", std::process::id()));
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let target = real.join("mod.js");
        std::fs::write(&target, "").unwrap();
        let link_dir = dir.join("link");
        let _ = std::fs::remove_file(&link_dir);
        std::os::unix::fs::symlink(&real, &link_dir).unwrap();
        let via_link = link_dir.join("mod.js");
        let finalized = finalize_resolved(via_link);
        assert_eq!(finalized, std::fs::canonicalize(&target).unwrap());
    }

    #[test]
    fn virtual_paths_pass_through() {
        assert_eq!(
            finalize_resolved(PathBuf::from("node:fs")),
            PathBuf::from("node:fs")
        );
        assert_eq!(
            finalize_resolved(PathBuf::from("oam:test")),
            PathBuf::from("oam:test")
        );
    }
}
