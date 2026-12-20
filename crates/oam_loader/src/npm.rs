//! Bare-specifier resolution against existing node_modules trees: the ones
//! `oam install` (`install.rs`) writes, and equally the ones npm or pnpm
//! installed.
//!
//! Implements the Node ESM algorithm: walk node_modules upward from the
//! referrer; inside a package honor the `exports` map (exclusive when
//! present — exact subpaths, single-`*` wildcards with longest-prefix
//! precedence, condition objects in declaration order with conditions
//! ["node", "import", "default"], arrays as fallback chains, null as an
//! explicit block) and otherwise the legacy main/index rules. An import
//! stops at the first matching package directory. `require()` shares the
//! walk and the exports algorithm, with node's CommonJS differences: for a
//! package WITHOUT an exports map it tries every node_modules directory up
//! the tree in turn (and takes a plain `node_modules/name.js` file).
//!
//! Documented divergence: for legacy IMPORT entry resolution we honor the
//! bundler-standard "module" field before "main" — Node ignores it — but
//! only when the file it names is ESM by [`module_kind`]: a `.mjs` (or
//! other ESM extension) or a `.js` under `"type": "module"`. A typeless `.js`
//! module build (the common `"module": "dist/x.esm.js"` shape) is skipped for
//! `main`, as Node does. `require()` resolution uses "main" only, exactly
//! like Node: CJS callers expect the CJS build.
//!
//! Node builtins (prefixed or bare) resolve to virtual `node:NAME` paths
//! when wave 1 ships them (SUPPORTED_BUILTINS); recognized-but-unshipped
//! builtins gate on OAM-MOD0006. Exports-blocked subpaths ->
//! OAM-MOD0007 (Node's ERR_PACKAGE_PATH_NOT_EXPORTED). Resolved CJS files
//! are no longer gated (OAM-MOD0005 retired) — the engine routes them
//! through CJS interop.

use oam_diagnostics::{Diagnostic, Origin, Severity};
use serde_json::Value;
use std::path::{Path, PathBuf};

use crate::resolver::Resolver;

/// How a resolution request reached us. Import = ESM `import` statements;
/// Require = `require()` calls inside CJS modules. They differ in exports
/// conditions, legacy entry fields, and extension probing — parameterized
/// here so the walk and the exports algorithm stay single-sourced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveMode {
    Import,
    Require,
}

impl ResolveMode {
    fn conditions(self) -> &'static [&'static str] {
        match self {
            ResolveMode::Import => &["node", "import", "default"],
            ResolveMode::Require => &["node", "require", "default"],
        }
    }

    /// Legacy entry fields, in precedence order (see module docs for the
    /// "module"-field divergence on the import side).
    fn entry_fields(self) -> &'static [&'static str] {
        match self {
            ResolveMode::Import => &["module", "main"],
            ResolveMode::Require => &["main"],
        }
    }

    fn probe(self, raw: &Path) -> Option<PathBuf> {
        match self {
            ResolveMode::Import => probe_legacy(raw),
            ResolveMode::Require => probe_require(raw),
        }
    }
}

/// Node builtin module names (bare or node:-prefixed) as of Node 26.
const NODE_BUILTINS: [&str; 50] = [
    "assert",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "domain",
    "events",
    "fs",
    "http",
    "http2",
    "https",
    "inspector",
    "module",
    "net",
    "os",
    "path",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "repl",
    "stream",
    "string_decoder",
    "sys",
    "timers",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "v8",
    "vm",
    "wasi",
    "worker_threads",
    "zlib",
    // No `_stream_*` names: node v26 removed all six legacy stream aliases
    // (_stream_readable/_writable/_duplex/_transform/_passthrough/_wrap). A
    // bare `_stream_readable` is an ordinary package name again, and
    // `node:_stream_readable` an unknown builtin -- measured on v26.13.1.
    // Legacy http / tls module names node keeps require()able (and lists in
    // module.builtinModules): _http_common carries node's HTTPParser, the
    // rest the public pieces of http / tls (node_compat.js).
    "_http_agent",
    "_http_client",
    "_http_common",
    "_http_incoming",
    "_http_outgoing",
    "_http_server",
    "_tls_common",
    "_tls_wrap",
];

/// Builtins node has only under the `node:` prefix: the bare name is an
/// ordinary package. Recognized so `node:sqlite` says it is a builtin oam
/// does not implement, rather than that node has no such module. `node:test`
/// is shipped (SUPPORTED_BUILTINS).
const PREFIX_ONLY_BUILTINS: [&str; 3] = ["sea", "sqlite", "test/reporters"];

/// node: compat wave 1 + wave 2 stubs — builtins that resolve to virtual
/// node:NAME paths the engine instantiates from the snapshot registry.
/// Recognized names outside this list gate on OAM-MOD0006 with a precise
/// pointer.
///
/// No `internal/...` name belongs here: internals resolve only through
/// `crate::is_exposed_internal` (--expose-internals), as in node, where
/// `node:internal/errors` without the flag is ERR_UNKNOWN_BUILTIN_MODULE.
/// The engine's own code reaches its internal modules through the snapshot
/// registry, never through this resolver.
const SUPPORTED_BUILTINS: [&str; 61] = [
    "assert",
    "assert/strict",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "dns/promises",
    "domain",
    "events",
    "fs",
    "fs/promises",
    "http",
    "http2",
    "https",
    "inspector",
    "module",
    "net",
    "os",
    "path",
    "path/posix",
    "path/win32",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "readline/promises",
    "repl",
    "stream",
    "stream/consumers",
    "stream/promises",
    "stream/web",
    "string_decoder",
    "sys",
    "test",
    "timers",
    "timers/promises",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "util/types",
    "v8",
    "vm",
    "worker_threads",
    "zlib",
    "_http_agent",
    "_http_client",
    "_http_common",
    "_http_incoming",
    "_http_outgoing",
    "_http_server",
    "_tls_common",
    "_tls_wrap",
];

/// Subpath builtins Node recognizes by EXACT name. Anything else with a
/// slash ('process/browser', 'fs/foo', 'buffer/') is NOT a builtin — it
/// falls through to node_modules resolution like Node does (the userland
/// 'process' package ships process/browser, and packages require it).
const SUBPATH_BUILTINS: [&str; 12] = [
    "assert/strict",
    "dns/promises",
    "fs/promises",
    "inspector/promises",
    "path/posix",
    "path/win32",
    "readline/promises",
    "stream/consumers",
    "stream/promises",
    "stream/web",
    "timers/promises",
    "util/types",
];

fn diag(code: &str, message: String) -> Diagnostic {
    Diagnostic::new(code, Severity::Error, Origin::Resolve, message)
}

/// Cache of package.json path -> parsed JSON value. Avoids re-reading and
/// re-parsing the same package.json on every resolve/module_kind call.
fn cached_manifest(path: &Path) -> Option<serde_json::Value> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Option<serde_json::Value>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = map.get(path) {
        return cached.clone();
    }
    let result = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok());
    map.insert(path.to_path_buf(), result.clone());
    result
}

/// Exact-name builtin check (Node semantics): 'fs' and 'fs/promises' are
/// builtins; 'fs/foo' and 'process/browser' are NOT.
pub(crate) fn is_node_builtin(specifier: &str) -> bool {
    use std::collections::HashSet;
    use std::sync::OnceLock;
    static BUILTINS: OnceLock<HashSet<&str>> = OnceLock::new();
    let set = BUILTINS.get_or_init(|| {
        let mut s = HashSet::with_capacity(NODE_BUILTINS.len() + SUBPATH_BUILTINS.len());
        s.extend(NODE_BUILTINS.iter().copied());
        s.extend(SUBPATH_BUILTINS.iter().copied());
        s
    });
    let name = specifier.strip_prefix("node:").unwrap_or(specifier);
    set.contains(name)
}

/// The package that owns `file`: (package_dir, parsed_manifest) of its
/// [`package_scope`] -- the nearest package.json above it, the walk stopping
/// at a node_modules directory, as node's LOOKUP_PACKAGE_SCOPE does. Subpath
/// imports (#xxx) are anchored to this package, per Node's subpath-imports
/// spec.
fn find_owning_package(resolver: &Resolver, file: &Path) -> Option<(PathBuf, Value)> {
    let manifest_path = resolver.package_scope(file)?;
    let dir = manifest_path.parent()?.to_path_buf();
    let manifest = cached_manifest(&manifest_path).unwrap_or(Value::Null);
    Some((dir, manifest))
}

/// Resolve a `#xxx` subpath-import specifier against the importing package's
/// `imports` field (per the Node packages spec). Targets may be relative
/// (`./...` within the package) or bare (resolved through node_modules from
/// the package root, exactly like a regular bare import would be).
fn resolve_subpath_import(
    resolver: &Resolver,
    specifier: &str,
    referrer: &Path,
    mode: ResolveMode,
) -> Result<PathBuf, Diagnostic> {
    let Some((pkg_dir, manifest)) = find_owning_package(resolver, referrer) else {
        return Err(diag(
            "OAM-MOD0002",
            format!(
                "subpath import '{specifier}' has no owning package.json above {}",
                referrer.display()
            ),
        ));
    };
    let Some(imports) = manifest.get("imports") else {
        return Err(diag(
            "OAM-MOD0007",
            format!(
                "subpath import '{specifier}' is not declared in {}/package.json (no 'imports' field)",
                pkg_dir.display()
            ),
        ));
    };
    let target =
        exports_resolve(imports, specifier, mode.conditions()).map_err(|reason| match reason {
            ExportsError::NotExported => diag(
                "OAM-MOD0007",
                format!(
                    "subpath import '{specifier}' is not declared in {}/package.json imports",
                    pkg_dir.display()
                ),
            ),
            ExportsError::InvalidTarget(target) => diag(
                "OAM-MOD0002",
                format!(
                    "{}/package.json imports has invalid target '{target}' for '{specifier}'",
                    pkg_dir.display()
                ),
            ),
            ExportsError::InvalidSubpath(target) => diag(
                "OAM-MOD0002",
                format!(
                    "invalid subpath import '{specifier}': it maps to '{target}' through {}/package.json imports, \
                     and a '.', '..' or 'node_modules' segment is not allowed there",
                    pkg_dir.display()
                ),
            ),
        })?;
    // Per spec: a target starting with './' is package-relative; anything else
    // is a bare specifier resolved as a regular import from the package root.
    if let Some(rel) = target.strip_prefix("./") {
        let path = pkg_dir.join(rel);
        if !crate::pathutil::is_file(&path) {
            return Err(diag(
                "OAM-MOD0002",
                format!(
                    "subpath import '{specifier}' -> {} which does not exist",
                    path.display()
                ),
            ));
        }
        return Ok(path);
    }
    // A target that is itself a '#' name is a package name to node, never a
    // second trip through `imports` (which could chase its own tail); no
    // installable package has such a name.
    if target.starts_with('#') {
        return Err(diag(
            "OAM-MOD0002",
            format!(
                "subpath import '{specifier}' -> '{target}': cannot find package '{target}' \
                 (an imports target is a file or a package, not another '#' import)"
            ),
        ));
    }
    // Bare target: re-enter resolve_bare from the owning package's root. A
    // pseudo file under pkg_dir gives the node_modules walk the right anchor
    // (resolve_bare's loop starts at referrer.parent()).
    resolve_bare_in(
        resolver,
        &target,
        &pkg_dir.join("__oam_subpath_anchor"),
        mode,
    )
}

/// npm packages oam provides NATIVELY, shadowing any installed copy. They
/// resolve to the matching `oam:` virtual builtin before the node_modules
/// walk (the Bun/Deno approach). `undici` is shadowed because the real
/// package does not run on oam (it pulls node:sqlite + a WASM HTTP stack).
/// The shim carries a dispatcher's connection policy onto oam's fetch -- its
/// `connect` function, `connect` options and `connect.lookup` -- and refuses
/// a dispatcher it cannot run as undici would (an overridden `dispatch()`,
/// `interceptors`) rather than send the request without it (js/undici.js).
fn shadowed_builtin(specifier: &str) -> Option<&'static str> {
    match specifier {
        "undici" => Some("oam:undici"),
        _ => None,
    }
}

/// Resolve a bare specifier from `referrer` against node_modules.
///
/// Unit tests only: the resolver itself goes through [`resolve_bare_in`], so
/// this default-resolver wrapper would otherwise be an unused public item.
#[cfg(test)]
pub(crate) fn resolve_bare(
    specifier: &str,
    referrer: &Path,
    mode: ResolveMode,
) -> Result<PathBuf, Diagnostic> {
    resolve_bare_in(
        &crate::resolver::default_resolver(),
        specifier,
        referrer,
        mode,
    )
}

/// [`resolve_bare`] against an explicit `Resolver`, so a `#xxx` subpath
/// import's package-scope lookup goes through that resolver's memo.
pub(crate) fn resolve_bare_in(
    resolver: &Resolver,
    specifier: &str,
    referrer: &Path,
    mode: ResolveMode,
) -> Result<PathBuf, Diagnostic> {
    // Subpath imports (#xxx): resolved against the owning package's
    // package.json `imports` field (per Node's subpath-imports spec).
    // chalk and many other published packages use this to expose
    // package-private modules; the resolver MUST honor it before trying
    // node_modules (#xxx would never match a bare package name there).
    if specifier.starts_with('#') {
        return resolve_subpath_import(resolver, specifier, referrer, mode);
    }

    // Natively-shadowed packages (undici, ...) resolve to their oam: virtual
    // builtin, ahead of any installed node_modules copy.
    if let Some(virt) = shadowed_builtin(specifier) {
        return Ok(PathBuf::from(virt));
    }

    // oam: runtime modules. Same virtual-path mechanism as node: builtins;
    // the registry key is the FULL specifier.
    if let Some(rest) = specifier.strip_prefix("oam:") {
        match rest {
            "test" => return Ok(PathBuf::from("oam:test")),
            "permissions" => return Ok(PathBuf::from("oam:permissions")),
            "ai" => return Ok(PathBuf::from("oam:ai")),
            "mcp" => return Ok(PathBuf::from("oam:mcp")),
            _ => {}
        }
        return Err(diag(
            "OAM-MOD0006",
            format!(
                "'{specifier}' is not a known oam: module (available: oam:test, oam:permissions, oam:ai, oam:mcp)"
            ),
        ));
    }

    // `internal/...` under --expose-internals: a virtual path like any other
    // builtin, resolved from the snapshot's internal registry. Whether the
    // NAME actually exists is decided there, not here -- an unknown one
    // throws from the registry with the same shape Node gives. Under the
    // flag node accepts the `node:`-prefixed spelling too
    // (`require('node:internal/errors')`), so the prefix is optional here.
    let unprefixed = specifier.strip_prefix("node:").unwrap_or(specifier);
    if crate::is_exposed_internal(unprefixed) {
        return Ok(PathBuf::from(format!("node:{unprefixed}")));
    }

    if specifier.starts_with("node:") || is_node_builtin(specifier) {
        let name = specifier.strip_prefix("node:").unwrap_or(specifier);
        if SUPPORTED_BUILTINS.contains(&name) {
            // Virtual path; the engine instantiates the builtin from the
            // snapshot registry (never touches the filesystem).
            return Ok(PathBuf::from(format!("node:{name}")));
        }
        if is_node_builtin(specifier)
            || (specifier.starts_with("node:") && PREFIX_ONLY_BUILTINS.contains(&name))
        {
            // A name node has (a legacy alias like `_stream_wrap` included)
            // is never a package to install: say what it is.
            return Err(diag(
                "OAM-MOD0006",
                format!(
                    "'{specifier}' is a Node builtin module that oam does not implement yet \
                     (docs/node-divergences.md lists what is missing)",
                ),
            ));
        }
        // node:-prefixed but not a recognized builtin name — Node's
        // ERR_UNKNOWN_BUILTIN_MODULE, never a node_modules walk. The MESSAGE
        // is node's exact sentence (v26.13.1: "Error [ERR_UNKNOWN_BUILTIN_
        // MODULE]: No such built-in module: node:foo") so a test can assert
        // on the text; the CJS .code stays MODULE_NOT_FOUND (throw_error_
        // with_code hardwires it) because the ecosystem branches on that,
        // and node's own CJS side reports MODULE_NOT_FOUND here too.
        return Err(diag(
            "OAM-MOD0006",
            format!("No such built-in module: {specifier}"),
        ));
    }

    let (package, subpath) = split_specifier(specifier).ok_or_else(|| {
        diag(
            "OAM-MOD0002",
            format!("invalid package specifier '{specifier}'"),
        )
    })?;

    let mut searched = 0usize;
    // require() only: what the NEAREST package directory without the file
    // said, reported if no directory further up has it either.
    let mut nearest_failure: Option<Diagnostic> = None;
    let mut dir = referrer.parent().map(Path::to_path_buf);
    while let Some(current) = dir {
        let package_dir = current.join("node_modules").join(&package);
        if crate::pathutil::is_dir(&package_dir) {
            // An import stops at the first matching package directory, and so
            // does a require() of a package with an `exports` map: failures
            // inside it are real errors, not reasons to keep walking. A
            // require() of a package WITHOUT one is node's LOAD_AS_FILE /
            // LOAD_AS_DIRECTORY tried in each node_modules directory in turn,
            // so a file missing from the nearest copy is looked for in the
            // next one up.
            let result = resolve_in_package(&package_dir, &package, &subpath, specifier, mode);
            match (mode, result) {
                (ResolveMode::Require, Err(failure))
                    if failure.code == "OAM-MOD0002" && !has_exports_map(&package_dir) =>
                {
                    if nearest_failure.is_none() {
                        nearest_failure = Some(failure);
                    }
                }
                (_, result) => return result,
            }
        } else if let Some(found) = (mode == ResolveMode::Require
            && subpath == "."
            && crate::pathutil::is_dir(&current.join("node_modules")))
        .then(|| probe_require(&package_dir))
        .flatten()
        {
            // require('foo') also loads a plain file `node_modules/foo.js`
            // (LOAD_AS_FILE); an import never does. Only a directory that
            // HAS a node_modules is probed, so the walk up through the
            // ones without does not pay a stat per candidate extension.
            return Ok(found);
        }
        searched += 1;
        dir = current.parent().map(Path::to_path_buf);
    }
    if let Some(failure) = nearest_failure {
        return Err(failure);
    }
    Err(diag(
        "OAM-MOD0002",
        format!(
            "cannot find package '{package}' (searched node_modules in {searched} director{} \
             above {}); is it installed?",
            if searched == 1 { "y" } else { "ies" },
            referrer.display()
        ),
    ))
}

/// Resolve a `require()` specifier from the CJS module at `referrer`.
/// Covers the whole require surface: relative/absolute paths with Node's
/// CJS probing (exact, .js, .json, directory main/index), and bare
/// specifiers via the node_modules walk under require conditions. The
/// engine converts the Diagnostic's message into the thrown JS Error.
///
/// Successful file resolutions are realpath'd (Node's default
/// no-preserve-symlinks semantics) — see `resolve_import`.
///
/// Thin shim over `Resolver::resolve_require` on the current thread's
/// default `Resolver`; long-lived consumers should own a `Resolver` so
/// `clear_caches()` reaches the tsconfig state this reads.
pub fn resolve_require(specifier: &str, referrer: &Path) -> Result<PathBuf, Diagnostic> {
    resolve_require_with(&crate::resolver::default_resolver(), specifier, referrer)
}

/// `resolve_require` against an explicit `Resolver` (its tsconfig caches).
pub(crate) fn resolve_require_with(
    resolver: &Resolver,
    specifier: &str,
    referrer: &Path,
) -> Result<PathBuf, Diagnostic> {
    resolve_require_inner(resolver, specifier, referrer).map(crate::pathutil::finalize_resolved)
}

fn resolve_require_inner(
    resolver: &Resolver,
    specifier: &str,
    referrer: &Path,
) -> Result<PathBuf, Diagnostic> {
    // CJS treats bare '.' and '..' as relative directory requires (Node's
    // _resolveLookupPaths: any request starting with '.' is relative, so
    // '.' is the referrer's directory and '..' its parent, each resolved
    // as a directory via package.json main / index). ajv ships
    // `require("..")` in production code — this is not a corner case.
    if specifier == "." || specifier == ".." {
        let base = referrer.parent().unwrap_or_else(|| Path::new("."));
        let raw = if specifier == "." {
            base.to_path_buf()
        } else {
            base.parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| base.join(".."))
        };
        return probe_require(&raw).ok_or_else(|| {
            diag(
                "OAM-MOD0001",
                format!(
                    "Cannot find module '{specifier}' required from {}",
                    referrer.display()
                ),
            )
        });
    }
    // On Windows node's CJS loader also takes `.\x` and `..\x` as relative
    // (_resolveLookupPaths checks for `\` after the dot there) and a rooted
    // `\x` as absolute on the referrer's drive (path.win32.isAbsolute);
    // joining a rooted path onto `base` keeps base's drive prefix.
    let windows_relative = cfg!(windows)
        && (specifier.starts_with(".\\")
            || specifier.starts_with("..\\")
            || specifier.starts_with('\\'));
    if specifier.starts_with("./")
        || specifier.starts_with("../")
        || specifier.starts_with('/')
        || windows_relative
    {
        let base = referrer.parent().unwrap_or_else(|| Path::new("."));
        let raw = base.join(specifier);
        return probe_require(&raw).ok_or_else(|| {
            diag(
                "OAM-MOD0001",
                format!(
                    "Cannot find module '{specifier}' required from {}",
                    referrer.display()
                ),
            )
        });
    }
    if Path::new(specifier).is_absolute() {
        let raw = PathBuf::from(specifier);
        return probe_require(&raw).ok_or_else(|| {
            diag(
                "OAM-MOD0001",
                format!(
                    "Cannot find module '{specifier}' required from {}",
                    referrer.display()
                ),
            )
        });
    }
    // Builtins bypass tsconfig paths entirely, exactly as the import side
    // does (`Resolver::resolve_import_inner`): a catch-all `"*"` pattern
    // (the `"*": ["node_modules/*"]` idiom) must not turn `require('fs')`
    // into a project file while `import 'fs'` still returns the builtin --
    // two identities for 'fs' in one run.
    if crate::is_builtin_specifier(specifier) {
        return resolve_bare_in(resolver, specifier, referrer, ResolveMode::Require);
    }
    // Bare specifier: tsconfig paths get first crack (mirrors
    // `Resolver::resolve_import_inner`), then the Node CJS node_modules walk.
    let mut consulted_paths = false;
    if let Some(config) = crate::tsconfig::load_for_with(resolver, referrer) {
        consulted_paths = true;
        for raw in crate::tsconfig::match_specifier(&config, specifier) {
            if let Some(found) = ResolveMode::Require.probe(&raw) {
                return Ok(found);
            }
        }
    }
    resolve_bare_in(resolver, specifier, referrer, ResolveMode::Require).map_err(|mut failure| {
        if consulted_paths && failure.code == "OAM-MOD0002" {
            failure
                .message
                .push_str(" (tsconfig paths were consulted; no pattern produced a file)");
        }
        failure
    })
}

/// "pkg" / "pkg/sub" / "@scope/pkg" / "@scope/pkg/sub" -> (name, "." or "./sub")
fn split_specifier(specifier: &str) -> Option<(String, String)> {
    let mut parts = specifier.splitn(if specifier.starts_with('@') { 3 } else { 2 }, '/');
    let name = if specifier.starts_with('@') {
        let scope = parts.next()?;
        let pkg = parts.next()?;
        if pkg.is_empty() {
            return None;
        }
        format!("{scope}/{pkg}")
    } else {
        parts.next()?.to_string()
    };
    if name.is_empty() {
        return None;
    }
    let rest = parts.next().unwrap_or("");
    let subpath = if rest.is_empty() {
        ".".to_string()
    } else {
        format!("./{rest}")
    };
    Some((name, subpath))
}

/// A manifest's `exports` map, if it has one. node tests `exports != null`,
/// so an explicit `"exports": null` is a package without a map (legacy
/// main/index resolution), not one that exports nothing.
fn exports_map(manifest: &Value) -> Option<&Value> {
    manifest.get("exports").filter(|exports| !exports.is_null())
}

/// Whether the package at `package_dir` declares an `exports` map.
fn has_exports_map(package_dir: &Path) -> bool {
    cached_manifest(&package_dir.join("package.json"))
        .is_some_and(|manifest| exports_map(&manifest).is_some())
}

fn resolve_in_package(
    package_dir: &Path,
    package: &str,
    subpath: &str,
    specifier: &str,
    mode: ResolveMode,
) -> Result<PathBuf, Diagnostic> {
    let manifest_path = package_dir.join("package.json");
    let manifest: Value = cached_manifest(&manifest_path).unwrap_or(Value::Null);

    let resolved = if let Some(exports) = exports_map(&manifest) {
        let target =
            exports_resolve(exports, subpath, mode.conditions()).map_err(
                |reason| match reason {
                    ExportsError::NotExported => diag(
                        "OAM-MOD0007",
                        format!(
                            "subpath '{subpath}' is not exported by {package} \
                     (its exports map does not allow it)"
                        ),
                    ),
                    ExportsError::InvalidTarget(target) => diag(
                        "OAM-MOD0002",
                        format!("package {package} has an invalid exports target '{target}'"),
                    ),
                    ExportsError::InvalidSubpath(target) => diag(
                        "OAM-MOD0002",
                        format!(
                            "invalid specifier '{specifier}': subpath '{subpath}' of {package} \
                             maps to '{target}', and a '.', '..' or 'node_modules' segment \
                             is not allowed there"
                        ),
                    ),
                },
            )?;
        let path = package_dir.join(target.trim_start_matches("./"));
        if !crate::pathutil::is_file(&path) {
            return Err(diag(
                "OAM-MOD0002",
                format!(
                    "package {package} exports '{subpath}' -> {} which does not exist",
                    path.display()
                ),
            ));
        }
        path
    } else if subpath != "." {
        // No exports map: subpaths hit the filesystem with legacy probing.
        let raw = package_dir.join(subpath.trim_start_matches("./"));
        mode.probe(&raw).ok_or_else(|| {
            diag(
                "OAM-MOD0002",
                format!("cannot resolve '{specifier}': no file at {}", raw.display()),
            )
        })?
    } else {
        // Legacy entry (per mode — see module docs) falling back to index.js.
        // The import-side `module`-field preference (the bundler ESM build)
        // only wins if `module_kind` already calls the file ESM: an ESM
        // extension, or `"type": "module"`. `module_kind` cannot read syntax,
        // so it calls every typeless `.js` CJS -- including an ESM build like
        // turndown's `module: ./x.es.js` (with `main: ./x.cjs.js`, no `type`).
        // That file would run (as ESM, by the engine's syntax test), but we
        // take `main` for it, which is what Node loads: it ignores `module`
        // entirely. So the preference is observable only for `.mjs` / `type:
        // module` targets.
        let mut chosen: Option<(&str, PathBuf)> = None;
        for field in mode.entry_fields() {
            let Some(entry) = manifest.get(*field).and_then(Value::as_str) else {
                continue;
            };
            let Some(found) = mode.probe(&package_dir.join(entry)) else {
                continue;
            };
            if *field == "module" && module_kind(&found) == ModuleKind::Cjs {
                // `module` promised ESM but the file is CJS -> skip to `main`.
                continue;
            }
            chosen = Some((entry, found));
            break;
        }
        match chosen {
            Some((_, found)) => found,
            None => {
                // No usable declared entry: fall back to index.js probing.
                let raw = package_dir.join("index.js");
                mode.probe(&raw).ok_or_else(|| {
                    diag(
                        "OAM-MOD0002",
                        format!(
                            "package {package} has no resolvable entry (main/module/index) under {}",
                            package_dir.display()
                        ),
                    )
                })?
            }
        }
    };
    // Final guard: even if a package's exports / main / module field points
    // at a declaration file (rare but real -- some types-only packages or
    // misconfigured dual builds do this), loading it as a runtime module is
    // always wrong. Reject with MOD0001 plus a hint so the user knows why
    // the bare-import didn't work. (Declaration files are types-only; the
    // same check the directory-probe path applies to its candidates.)
    if crate::is_declaration_file(&resolved) {
        return Err(diag(
            "OAM-MOD0001",
            format!(
                "package {package} resolves '{specifier}' to {} which is a TypeScript \
                 declaration file (types-only) -- cannot load as a runtime module",
                resolved.display()
            ),
        ));
    }
    Ok(resolved)
}

/// `raw` with `.ext` appended to its last component, built on the OsString so
/// a name that is not valid Unicode survives (`Path::display` would put
/// U+FFFD in it and name a different file). Appending, not `with_extension`,
/// keeps a dotted basename: `my.module` -> `my.module.js`.
pub(crate) fn append_ext(raw: &Path, ext: &str) -> PathBuf {
    let mut s = raw.as_os_str().to_os_string();
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}

/// Legacy probing (import side): exact, +.js, /index.js.
fn probe_legacy(raw: &Path) -> Option<PathBuf> {
    if crate::pathutil::is_file(raw) {
        return Some(raw.to_path_buf());
    }
    let with_js = append_ext(raw, "js");
    if crate::pathutil::is_file(&with_js) {
        return Some(with_js);
    }
    let index = raw.join("index.js");
    crate::pathutil::is_file(&index).then_some(index)
}

/// Node's CJS LOAD_AS_FILE + LOAD_AS_DIRECTORY: exact, +.js, +.json, +.node,
/// then directory (package.json "main" probed as a file/index, then
/// index.js, index.json, index.node). A `.node` file found here still loads
/// only through the engine's native-addon opt-in.
fn probe_require(raw: &Path) -> Option<PathBuf> {
    fn as_file(raw: &Path) -> Option<PathBuf> {
        if crate::pathutil::is_file(raw) {
            return Some(raw.to_path_buf());
        }
        // Node's LOAD_AS_FILE order: .js, .json, .node.
        for ext in ["js", "json", "node"] {
            let candidate = append_ext(raw, ext);
            if crate::pathutil::is_file(&candidate) {
                return Some(candidate);
            }
        }
        None
    }
    fn as_index(dir: &Path) -> Option<PathBuf> {
        // Node's LOAD_INDEX order: index.js, index.json, index.node.
        for index in ["index.js", "index.json", "index.node"] {
            let candidate = dir.join(index);
            if crate::pathutil::is_file(&candidate) {
                return Some(candidate);
            }
        }
        None
    }

    if let Some(found) = as_file(raw) {
        return Some(found);
    }
    if crate::pathutil::is_dir(raw) {
        let main = cached_manifest(&raw.join("package.json")).and_then(|manifest| {
            manifest
                .get("main")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        if let Some(main) = main {
            let target = raw.join(main);
            if let Some(found) = as_file(&target).or_else(|| as_index(&target)) {
                return Some(found);
            }
        }
        return as_index(raw);
    }
    None
}

/// The kind the file at `path` runs as before its source is looked at.
///
/// Extensions are authoritative: .mjs/.mts/.ts/.tsx are ESM, .cjs/.cts are
/// CJS (TypeScript is always ESM in oam unless explicitly .cts). Otherwise
/// the nearest package.json "type" decides, walking up and stopping at a
/// node_modules boundary, per node.
///
/// A file with no "type" to go by (none, or a value other than "module" or
/// "commonjs", which node reads as none) is one node decides by its syntax
/// ([`kind_from_syntax`]): CommonJS unless it has module syntax. This
/// function cannot read the syntax, so it answers CommonJS -- node's answer
/// for every such file without an import, export, import.meta or top-level
/// await -- and the engine, which can, asks `contains_module_syntax` for
/// the rest. (oam once ran a typeless project .js as ESM regardless; that
/// divergence is gone.) The one exception is a typeless .jsx outside
/// node_modules: node runs no JSX at all, so there is no node answer to
/// follow, and it stays ESM -- like .ts/.tsx -- as JSX is written.
pub fn module_kind(path: &Path) -> ModuleKind {
    let extension = path.extension().and_then(|e| e.to_str());
    match extension {
        Some("mjs" | "mts" | "ts" | "tsx") => return ModuleKind::Esm,
        // .node addons ride the CJS/require machinery, per Node.
        Some("cjs" | "cts" | "node") => return ModuleKind::Cjs,
        _ => {}
    }
    match declared_package_type(path) {
        Some(PackageType::Module) => ModuleKind::Esm,
        Some(PackageType::Commonjs) => ModuleKind::Cjs,
        None | Some(PackageType::Other) if extension == Some("jsx") && !in_node_modules(path) => {
            ModuleKind::Esm
        }
        None | Some(PackageType::Other) => ModuleKind::Cjs,
    }
}

/// Whether node decides the kind of the file at `path` by its syntax -- its
/// containsModuleSyntax test -- rather than by its extension or package.json
/// "type": a .js (or extensionless, or otherwise unknown-extension) file
/// whose nearest package.json has no "type" (or one that is neither "module"
/// nor "commonjs"), or that has no package.json above it at all. node does
/// this inside node_modules too. TypeScript and JSX are left to
/// [`module_kind`]'s extension policy, and JSON, addons and WebAssembly are
/// never source to test.
pub fn kind_from_syntax(path: &Path) -> bool {
    let fixed = matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("mjs" | "mts" | "ts" | "tsx" | "cjs" | "cts" | "jsx" | "node" | "json" | "wasm")
    );
    !fixed && matches!(declared_package_type(path), None | Some(PackageType::Other))
}

/// The kind node itself takes a file for before it looks at its syntax:
/// .mjs/.mts ESM, .cjs/.cts CJS, and otherwise the nearest package.json
/// "type" -- None for a file with none (a typeless .js/.jsx/.ts/.tsx), the
/// files node decides by whether their syntax is a module's. oam decides a
/// typeless .js the same way ([`kind_from_syntax`]); a typeless .ts/.tsx it
/// runs as ESM ([`module_kind`]), so where the difference is observable for
/// one (when nextTick runs, #345) oam follows node's decision.
pub fn node_declared_module_kind(path: &Path) -> Option<ModuleKind> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("mjs" | "mts") => Some(ModuleKind::Esm),
        Some("cjs" | "cts" | "node") => Some(ModuleKind::Cjs),
        _ => match declared_package_type(path) {
            Some(PackageType::Module) => Some(ModuleKind::Esm),
            Some(PackageType::Commonjs) => Some(ModuleKind::Cjs),
            Some(PackageType::Other) | None => None,
        },
    }
}

/// Whether `path` lies under a node_modules directory.
pub(crate) fn in_node_modules(path: &Path) -> bool {
    path.components().any(|c| c.as_os_str() == "node_modules")
}

/// A package.json "type": "module", "commonjs", or another string -- which
/// node's package.json reader takes for none.
enum PackageType {
    Module,
    Commonjs,
    Other,
}

/// The package.json that scopes `path`, as node's getPackageScopeConfig finds
/// it: the nearest one above the file, the walk stopping at a node_modules
/// directory. None when there is none. It is the file node names in its
/// MODULE_TYPELESS_PACKAGE_JSON warning, and whose "type" decides a .js.
///
/// Memoized per starting directory on the thread's default resolver (see
/// [`crate::Resolver::package_scope`]): module-kind classification calls this
/// for every module several times per run.
pub fn package_scope(path: &Path) -> Option<PathBuf> {
    crate::resolver::default_resolver().package_scope(path)
}

/// The nearest package.json "type" above `path`, up to a node_modules
/// boundary, or None where the nearest package.json declares none (or there
/// is none).
fn declared_package_type(path: &Path) -> Option<PackageType> {
    let manifest_path = package_scope(path)?;
    let declared = cached_manifest(&manifest_path).and_then(|manifest| {
        manifest
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    match declared.as_deref() {
        Some("module") => Some(PackageType::Module),
        Some("commonjs") => Some(PackageType::Commonjs),
        Some(_) => Some(PackageType::Other),
        None => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleKind {
    Esm,
    Cjs,
}

enum ExportsError {
    NotExported,
    /// The map's target string is invalid (node's ERR_INVALID_PACKAGE_TARGET).
    InvalidTarget(String),
    /// The target is valid but the request's `*` match is not (node's
    /// ERR_INVALID_MODULE_SPECIFIER); carries the substituted target.
    InvalidSubpath(String),
}

/// PACKAGE_EXPORTS_RESOLVE, the subset that matters: exact subpaths,
/// single-* wildcards (longest-prefix wins), condition objects in
/// declaration order (serde_json's `preserve_order` feature is what makes
/// `Value::Object` iterate that way -- a sorted map made `default` beat
/// every other condition), arrays as fallbacks, null blocks.
fn exports_resolve(
    exports: &Value,
    subpath: &str,
    conditions: &[&str],
) -> Result<String, ExportsError> {
    // Sugar: a top-level string/array/conditions-object is the "." entry.
    // Map keys: exports uses './x' (and bare '.'), imports uses '#x'. Both
    // shapes route through this same function; the subpath shape (specifier
    // vs '.') matches the key shape.
    let as_map = match exports {
        Value::Object(map) if map.keys().any(|k| k.starts_with('.') || k.starts_with('#')) => {
            Some(map)
        }
        _ => None,
    };
    // An `imports` lookup is always for a '#' specifier, an `exports` one for
    // '.' or './x': the key shape tells the two fields apart, and only
    // `imports` may name another package as a target.
    let is_imports = subpath.starts_with('#');
    // node asks PACKAGE_TARGET_RESOLVE and reads both of its empty answers --
    // null (blocked) and undefined (no condition matched) -- as "not exported".
    let finish = |outcome: Result<TargetOutcome, ExportsError>| -> Result<String, ExportsError> {
        match outcome? {
            TargetOutcome::Resolved(target) => Ok(target),
            TargetOutcome::NoMatch | TargetOutcome::Blocked => Err(ExportsError::NotExported),
        }
    };
    let Some(map) = as_map else {
        if subpath == "." {
            return finish(resolve_target(exports, "", conditions, is_imports));
        }
        return Err(ExportsError::NotExported);
    };

    if let Some(value) = map.get(subpath) {
        return finish(resolve_target(value, "", conditions, is_imports));
    }

    // Wildcards: one '*' per key; the longest static prefix wins.
    let mut best: Option<(usize, &Value, String)> = None;
    for (key, value) in map {
        let Some(star) = key.find('*') else { continue };
        let (prefix, suffix) = (&key[..star], &key[star + 1..]);
        if subpath.len() >= prefix.len() + suffix.len()
            && subpath.starts_with(prefix)
            && subpath.ends_with(suffix)
        {
            let matched = subpath[prefix.len()..subpath.len() - suffix.len()].to_string();
            if best.as_ref().is_none_or(|(len, _, _)| prefix.len() > *len) {
                best = Some((prefix.len(), value, matched));
            }
        }
    }
    match best {
        Some((_, value, matched)) => {
            finish(resolve_target(value, &matched, conditions, is_imports))
        }
        None => Err(ExportsError::NotExported),
    }
}

/// What node's PACKAGE_TARGET_RESOLVE answers when it does not throw.
enum TargetOutcome {
    /// A target string: `./x` inside the package or, for `imports` only, a
    /// bare specifier to resolve as a package from the package root.
    Resolved(String),
    /// node's `undefined`: no condition of an object matched. An enclosing
    /// conditions object goes on to its next key.
    NoMatch,
    /// node's `null`: the target is explicitly blocked. An enclosing
    /// conditions object stops here; an enclosing array tries its next entry.
    Blocked,
}

/// Whether node's `new URL(target)` would accept `target`: it starts with a
/// URL scheme (`node:fs`, `https://x`, `C:/x`). node refuses such a string as
/// an `imports` target (ERR_INVALID_PACKAGE_TARGET) rather than treat it as a
/// package name.
fn has_url_scheme(target: &str) -> bool {
    let Some(colon) = target.find(':') else {
        return false;
    };
    let mut scheme = target[..colon].chars();
    let Some(first) = scheme.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && scheme.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Whether `path` has a `.`, `..` or `node_modules` segment, split on `/` or
/// `\`, compared case-insensitively with percent-encoded characters decoded
/// (`%2e%2E`, `%6Eode_modules`) -- node's deprecatedInvalidSegmentRegEx. An
/// empty segment (`a//b`, a trailing `/`) only draws a deprecation warning in
/// node, so it is not counted.
fn has_invalid_segment(path: &str) -> bool {
    fn decode(segment: &str) -> Vec<u8> {
        let bytes = segment.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%'
                && let Some(hex) = segment.get(i + 1..i + 3)
                && let Ok(byte) = u8::from_str_radix(hex, 16)
            {
                out.push(byte.to_ascii_lowercase());
                i += 3;
                continue;
            }
            out.push(bytes[i].to_ascii_lowercase());
            i += 1;
        }
        out
    }
    path.split(['/', '\\'])
        .any(|segment| matches!(decode(segment).as_slice(), b"." | b".." | b"node_modules"))
}

fn resolve_target(
    target: &Value,
    matched: &str,
    conditions: &[&str],
    is_imports: bool,
) -> Result<TargetOutcome, ExportsError> {
    match target {
        Value::String(s) => {
            let substituted = s.replace('*', matched);
            if let Some(rest) = s.strip_prefix("./") {
                // node's resolvePackageTargetString: a `.`, `..` or
                // `node_modules` segment after the leading `./` makes the
                // target invalid (ERR_INVALID_PACKAGE_TARGET), and the same
                // segment in the `*` match makes the request invalid
                // (ERR_INVALID_MODULE_SPECIFIER), so neither can name a file
                // outside the package.
                if has_invalid_segment(rest) {
                    return Err(ExportsError::InvalidTarget(substituted));
                }
                if has_invalid_segment(matched) {
                    return Err(ExportsError::InvalidSubpath(substituted));
                }
                return Ok(TargetOutcome::Resolved(substituted));
            }
            // `imports` (never `exports`) may map to another package: any
            // target that is not relative, absolute or URL-shaped is a bare
            // specifier for the caller to resolve from the package root.
            let bare = is_imports
                && !s.is_empty()
                && !s.starts_with("../")
                && !s.starts_with('/')
                && !has_url_scheme(s);
            if bare {
                Ok(TargetOutcome::Resolved(substituted))
            } else {
                Err(ExportsError::InvalidTarget(substituted))
            }
        }
        Value::Object(branches) => {
            for (condition, value) in branches {
                if condition == "default" || conditions.contains(&condition.as_str()) {
                    // A matching condition whose own target matched nothing
                    // (a nested conditions object with no branch for us) does
                    // not end the search: node continues with the next key.
                    // An explicit null, or an invalid target, does end it.
                    match resolve_target(value, matched, conditions, is_imports)? {
                        TargetOutcome::NoMatch => continue,
                        outcome => return Ok(outcome),
                    }
                }
            }
            Ok(TargetOutcome::NoMatch)
        }
        Value::Array(options) => {
            // A fallback array skips entries that are invalid, blocked or
            // unmatched, and answers with how the last invalid or blocked one
            // failed (node keeps `lastException`); an empty array is blocked.
            // Only an invalid TARGET is skipped: an invalid `*` match is a
            // fault of the request, and node rethrows it at once.
            let mut last: Result<TargetOutcome, ExportsError> = Ok(if options.is_empty() {
                TargetOutcome::Blocked
            } else {
                TargetOutcome::NoMatch
            });
            for option in options {
                match resolve_target(option, matched, conditions, is_imports) {
                    Ok(TargetOutcome::Resolved(resolved)) => {
                        return Ok(TargetOutcome::Resolved(resolved));
                    }
                    Ok(TargetOutcome::NoMatch) => {}
                    Err(ExportsError::InvalidSubpath(target)) => {
                        return Err(ExportsError::InvalidSubpath(target));
                    }
                    other => last = other,
                }
            }
            last
        }
        Value::Null => Ok(TargetOutcome::Blocked),
        other => Err(ExportsError::InvalidTarget(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn splits_specifiers() {
        assert_eq!(
            split_specifier("lodash"),
            Some(("lodash".into(), ".".into()))
        );
        assert_eq!(
            split_specifier("lodash/fp"),
            Some(("lodash".into(), "./fp".into()))
        );
        assert_eq!(
            split_specifier("@scope/pkg"),
            Some(("@scope/pkg".into(), ".".into()))
        );
        assert_eq!(
            split_specifier("@scope/pkg/deep/sub"),
            Some(("@scope/pkg".into(), "./deep/sub".into()))
        );
        assert_eq!(split_specifier("@scope"), None);
    }

    #[test]
    fn builtins_detected_bare_and_prefixed() {
        assert!(is_node_builtin("fs"));
        assert!(is_node_builtin("node:fs"));
        assert!(is_node_builtin("fs/promises"));
        assert!(!is_node_builtin("lodash"));
        // Exact-name semantics: builtin-prefixed subpaths are NOT builtins;
        // they resolve through node_modules (the userland 'process' package
        // ships process/browser).
        assert!(!is_node_builtin("process/browser"));
        assert!(!is_node_builtin("fs/foo"));
        assert!(!is_node_builtin("buffer/"));
    }

    const IMPORT: &[&str] = &["node", "import", "default"];
    const REQUIRE: &[&str] = &["node", "require", "default"];

    #[test]
    fn exports_sugar_and_conditions() {
        let exports = json!({ "import": "./esm.js", "require": "./cjs.cjs" });
        assert_eq!(
            exports_resolve(&exports, ".", IMPORT).ok().unwrap(),
            "./esm.js"
        );
        // The same map under require conditions picks the CJS build.
        assert_eq!(
            exports_resolve(&exports, ".", REQUIRE).ok().unwrap(),
            "./cjs.cjs"
        );
        let string_sugar = json!("./main.js");
        assert_eq!(
            exports_resolve(&string_sugar, ".", IMPORT).ok().unwrap(),
            "./main.js"
        );
        assert!(exports_resolve(&string_sugar, "./sub", IMPORT).is_err());
    }

    /// Conditions are matched in DECLARATION order, as Node does. With a
    /// key-sorted map, `default` (alphabetically first) won over `import`,
    /// `node` and `require` in every dual package that declared it -- the
    /// shape `{import, require, default}` with `default` LAST is the norm
    /// (yaml, tslib, ...), so this test would have failed on the old map.
    #[test]
    fn exports_conditions_match_in_declaration_order_not_key_order() {
        let exports = json!({
            ".": { "import": "./esm.mjs", "require": "./cjs.cjs", "default": "./default.cjs" }
        });
        assert_eq!(
            exports_resolve(&exports, ".", IMPORT).ok().unwrap(),
            "./esm.mjs"
        );
        assert_eq!(
            exports_resolve(&exports, ".", REQUIRE).ok().unwrap(),
            "./cjs.cjs"
        );
        // {node, default}: the node build, never the browser fallback.
        let dual_env = json!({ "node": "./node.js", "default": "./browser.js" });
        assert_eq!(
            exports_resolve(&dual_env, ".", IMPORT).ok().unwrap(),
            "./node.js"
        );
        assert_eq!(
            exports_resolve(&dual_env, ".", REQUIRE).ok().unwrap(),
            "./node.js"
        );
        // Declared FIRST, `default` legitimately wins -- order is the rule,
        // not a preference for named conditions.
        let default_first = json!({ "default": "./d.js", "import": "./esm.js" });
        assert_eq!(
            exports_resolve(&default_first, ".", IMPORT).ok().unwrap(),
            "./d.js"
        );
        // Subpath imports share the algorithm.
        let imports = json!({
            "#util": { "import": "./u.mjs", "require": "./u.cjs", "default": "./u-default.cjs" }
        });
        assert_eq!(
            exports_resolve(&imports, "#util", IMPORT).ok().unwrap(),
            "./u.mjs"
        );
    }

    // Subpath imports (#xxx) reuse exports_resolve with #-keyed maps. Verify
    // the algorithm covers the shapes that chalk + family ship.
    #[test]
    fn subpath_imports_match_string_target_and_wildcards() {
        let imports = json!({
            "#ansi-styles": "./source/vendor/ansi-styles/index.js",
            "#deep/*": "./src/deep/*.js",
            "#cond": { "import": "./esm.js", "require": "./cjs.js" },
        });
        // Exact key.
        assert_eq!(
            exports_resolve(&imports, "#ansi-styles", IMPORT)
                .ok()
                .unwrap(),
            "./source/vendor/ansi-styles/index.js"
        );
        // Wildcard subpath.
        assert_eq!(
            exports_resolve(&imports, "#deep/feature", IMPORT)
                .ok()
                .unwrap(),
            "./src/deep/feature.js"
        );
        // Conditions branch (import vs require).
        assert_eq!(
            exports_resolve(&imports, "#cond", IMPORT).ok().unwrap(),
            "./esm.js"
        );
        assert_eq!(
            exports_resolve(&imports, "#cond", REQUIRE).ok().unwrap(),
            "./cjs.js"
        );
        // Undeclared specifier rejected.
        assert!(matches!(
            exports_resolve(&imports, "#missing", IMPORT),
            Err(ExportsError::NotExported)
        ));
    }

    #[test]
    fn resolve_subpath_import_walks_to_owning_package_json() {
        // chalk's package.json imports map points #ansi-styles at a vendored
        // copy. Re-resolving the specifier from any file in chalk's tree
        // (nested deep, walking up to find the nearest package.json) must
        // produce the vendored path on disk.
        use std::sync::atomic::{AtomicU64, Ordering};
        static CNT: AtomicU64 = AtomicU64::new(0);
        let id = CNT.fetch_add(1, Ordering::Relaxed);
        let pkg = std::env::temp_dir().join(format!("oam-subpath-{}-{}", std::process::id(), id));
        let _ = std::fs::remove_dir_all(&pkg);
        let vendor = pkg.join("source/vendor/ansi-styles");
        std::fs::create_dir_all(&vendor).unwrap();
        std::fs::write(vendor.join("index.js"), "// vendored").unwrap();
        std::fs::write(
            pkg.join("package.json"),
            serde_json::to_string(&json!({
                "name": "chalk",
                "type": "module",
                "imports": {
                    "#ansi-styles": "./source/vendor/ansi-styles/index.js"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        // Referrer is a file inside the package (the import sites are in
        // chalk's own modules, not in node_modules above it).
        let referrer = pkg.join("source/index.js");
        std::fs::create_dir_all(referrer.parent().unwrap()).unwrap();
        std::fs::write(&referrer, "import '#ansi-styles';").unwrap();
        let resolved = resolve_bare("#ansi-styles", &referrer, ResolveMode::Import).unwrap();
        assert!(
            resolved.ends_with("source/vendor/ansi-styles/index.js"),
            "got {resolved:?}"
        );
        let _ = std::fs::remove_dir_all(&pkg);
    }

    /// A `#xxx` subpath import's package-scope lookup goes through the
    /// CALLER'S `Resolver` memo, not the thread-local default: a manifest
    /// created after the caller memoized the scope is unseen until that
    /// resolver's own `fs_layout_changed`.
    #[test]
    fn resolve_subpath_import_uses_the_callers_resolver_package_scope() {
        let proj = std::env::temp_dir().join(format!(
            "oam-subpath-caller-resolver-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&proj);
        let sub = proj.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(
            proj.join("package.json"),
            r##"{"name":"caller-pkg","imports":{"#alias":"./a.cjs"}}"##,
        )
        .unwrap();
        std::fs::write(proj.join("a.cjs"), "module.exports = 1;\n").unwrap();
        let referrer = sub.join("x.cjs");
        std::fs::write(&referrer, "").unwrap();

        // An explicit resolver, which does not follow the global layout epoch.
        let resolver = Resolver::new();
        // Prime the memo: sub has no package.json yet, so the walk finds the
        // project manifest.
        assert_eq!(
            resolver.package_scope(&referrer),
            Some(proj.join("package.json"))
        );

        // Add a nested manifest without announcing a layout change.
        std::fs::write(
            sub.join("package.json"),
            r##"{"name":"sub","type":"commonjs","imports":{"#alias":"./b.cjs"}}"##,
        )
        .unwrap();
        std::fs::write(sub.join("b.cjs"), "module.exports = 2;\n").unwrap();

        // The caller's memoized scope is used: proj/a.cjs, not sub/b.cjs
        // (which a regression to default_resolver() would walk fresh and find).
        let resolved = resolver.resolve_import("#alias", &referrer).unwrap();
        assert!(
            resolved.ends_with("a.cjs"),
            "expected the memoized project scope (a.cjs), got {resolved:?}"
        );

        // The explicit resolver's own invalidation reaches the memo.
        resolver.fs_layout_changed();
        let resolved = resolver.resolve_import("#alias", &referrer).unwrap();
        assert!(
            resolved.ends_with("b.cjs"),
            "expected the nested sub manifest (b.cjs) after fs_layout_changed, got {resolved:?}"
        );
        let _ = std::fs::remove_dir_all(&proj);
    }

    #[test]
    fn resolve_subpath_import_rejects_when_no_imports_field() {
        // A #-specifier in a package whose package.json has no imports field
        // is an error (MOD0007), distinct from "no package.json at all".
        use std::sync::atomic::{AtomicU64, Ordering};
        static CNT: AtomicU64 = AtomicU64::new(0);
        let id = CNT.fetch_add(1, Ordering::Relaxed);
        let pkg =
            std::env::temp_dir().join(format!("oam-subpath-noimp-{}-{}", std::process::id(), id));
        let _ = std::fs::remove_dir_all(&pkg);
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"pkg","type":"module"}"#,
        )
        .unwrap();
        let referrer = pkg.join("entry.js");
        std::fs::write(&referrer, "").unwrap();
        let err = resolve_bare("#missing", &referrer, ResolveMode::Import).unwrap_err();
        assert_eq!(err.code, "OAM-MOD0007", "got {err:?}");
        let _ = std::fs::remove_dir_all(&pkg);
    }

    #[test]
    fn exports_subpaths_and_wildcards() {
        let exports = json!({
            ".": { "import": "./index.js" },
            "./extra": "./lib/extra.js",
            "./features/*": "./src/features/*.js",
            "./features/deep/*": "./src/deep/*.js",
            "./blocked": null,
        });
        assert_eq!(
            exports_resolve(&exports, ".", IMPORT).ok().unwrap(),
            "./index.js"
        );
        assert_eq!(
            exports_resolve(&exports, "./extra", IMPORT).ok().unwrap(),
            "./lib/extra.js"
        );
        assert_eq!(
            exports_resolve(&exports, "./features/x", IMPORT)
                .ok()
                .unwrap(),
            "./src/features/x.js"
        );
        // Longest static prefix wins.
        assert_eq!(
            exports_resolve(&exports, "./features/deep/y", IMPORT)
                .ok()
                .unwrap(),
            "./src/deep/y.js"
        );
        assert!(matches!(
            exports_resolve(&exports, "./blocked", IMPORT),
            Err(ExportsError::NotExported)
        ));
        assert!(matches!(
            exports_resolve(&exports, "./secret", IMPORT),
            Err(ExportsError::NotExported)
        ));
    }

    #[test]
    fn exports_arrays_fall_back_and_bad_targets_error() {
        let exports = json!({ ".": [{ "browser": "./b.js" }, "./fallback.js"] });
        assert_eq!(
            exports_resolve(&exports, ".", IMPORT).ok().unwrap(),
            "./fallback.js"
        );
        let escape = json!({ ".": "../escape.js" });
        assert!(matches!(
            exports_resolve(&escape, ".", IMPORT),
            Err(ExportsError::InvalidTarget(_))
        ));
    }

    #[test]
    fn exports_reject_dot_and_node_modules_segments() {
        // A target segment after the leading './' (ERR_INVALID_PACKAGE_TARGET).
        for target in [
            "./../x.js",
            "./a/../../x.js",
            "./a/./x.js",
            "./node_modules/dep/x.js",
            "./%2E%2e/x.js",
            "./Node_Modules/dep/x.js",
            "./a\\..\\x.js",
        ] {
            let exports = json!({ ".": target });
            assert!(
                matches!(
                    exports_resolve(&exports, ".", IMPORT),
                    Err(ExportsError::InvalidTarget(_))
                ),
                "{target}"
            );
        }
        // The same segment in a `*` match (ERR_INVALID_MODULE_SPECIFIER).
        let exports = json!({ "./features/*": "./src/features/*.js" });
        for subpath in [
            "./features/../../x",
            "./features/a/../../../x",
            "./features/./x",
            "./features/node_modules/x",
            "./features/%2e%2e/x",
        ] {
            assert!(
                matches!(
                    exports_resolve(&exports, subpath, IMPORT),
                    Err(ExportsError::InvalidSubpath(_))
                ),
                "{subpath}"
            );
        }
        // An invalid `*` match ends a fallback array (node rethrows anything
        // but ERR_INVALID_PACKAGE_TARGET); it does not fall through to the
        // bare `imports` target after it.
        let imports = json!({ "#f/*": ["./src/*.js", "dep/*"] });
        assert!(matches!(
            exports_resolve(&imports, "#f/../x", IMPORT),
            Err(ExportsError::InvalidSubpath(_))
        ));
        // Dots inside a segment, and empty segments, stay valid.
        assert_eq!(
            exports_resolve(&exports, "./features/a..b/x.y", IMPORT)
                .ok()
                .unwrap(),
            "./src/features/a..b/x.y.js"
        );
        let folder = json!({ "./dist/*": "./dist//*" });
        assert_eq!(
            exports_resolve(&folder, "./dist/x.js", IMPORT)
                .ok()
                .unwrap(),
            "./dist//x.js"
        );
    }

    #[test]
    fn module_kind_extensions_are_authoritative() {
        assert_eq!(module_kind(Path::new("x.ts")), ModuleKind::Esm);
        assert_eq!(module_kind(Path::new("x.mts")), ModuleKind::Esm);
        assert_eq!(module_kind(Path::new("x.mjs")), ModuleKind::Esm);
        assert_eq!(module_kind(Path::new("x.cjs")), ModuleKind::Cjs);
        assert_eq!(module_kind(Path::new("x.cts")), ModuleKind::Cjs);
    }

    #[test]
    fn resolve_bare_happy_path_walks_node_modules() {
        let dir = std::env::temp_dir().join(format!("oam-npm-6-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("node_modules/lodash")).unwrap();
        std::fs::write(
            dir.join("node_modules/lodash/package.json"),
            serde_json::to_string(&json!({
                "name": "lodash",
                "main": "index.js",
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("node_modules/lodash/index.js"), "").unwrap();
        let entry = dir.join("entry.ts");
        std::fs::write(&entry, "").unwrap();
        let resolved = resolve_bare("lodash", &entry, ResolveMode::Import).unwrap();
        assert!(
            resolved.ends_with("node_modules/lodash/index.js"),
            "got {resolved:?}"
        );
    }

    #[test]
    fn resolve_require_dot_and_dotdot_are_relative_directory_requires() {
        let dir = std::env::temp_dir().join(format!("oam-npm-dot-{}", std::process::id()));
        // pkg/package.json main -> index.js; pkg/lib/child.js does require('..')
        std::fs::create_dir_all(dir.join("pkg/lib")).unwrap();
        std::fs::write(
            dir.join("pkg/package.json"),
            serde_json::to_string(&json!({ "name": "pkg", "main": "index.js" })).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("pkg/index.js"), "").unwrap();
        std::fs::write(dir.join("pkg/lib/index.js"), "").unwrap();
        let child = dir.join("pkg/lib/child.js");
        std::fs::write(&child, "").unwrap();

        let parent = resolve_require("..", &child).expect("require('..') resolves parent dir");
        assert!(parent.ends_with("index.js"), "got {parent:?}");
        assert!(
            parent.parent().unwrap().ends_with("pkg"),
            "'..' must land on the package dir's main, got {parent:?}"
        );
        let here = resolve_require(".", &child).expect("require('.') resolves own dir");
        assert!(here.ends_with("index.js"), "got {here:?}");
        assert!(
            here.parent().unwrap().ends_with("lib"),
            "'.' must land on the referrer's dir index, got {here:?}"
        );
    }

    #[test]
    fn probe_require_finds_index_node_last() {
        let dir = std::env::temp_dir().join(format!("oam-npm-idxnode-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("addon")).unwrap();
        std::fs::write(dir.join("addon/index.node"), "").unwrap();
        let found = probe_require(&dir.join("addon")).expect("index.node");
        assert!(found.ends_with("addon/index.node"), "got {found:?}");
        // index.js and index.json come first.
        std::fs::write(dir.join("addon/index.json"), "{}").unwrap();
        let found = probe_require(&dir.join("addon")).unwrap();
        assert!(found.ends_with("addon/index.json"), "got {found:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn extension_probing_keeps_non_utf8_names() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!("oam-npm-nonutf8-{}", std::process::id()));
        let sub = dir.join(OsStr::from_bytes(b"d\xff"));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("m.js"), "").unwrap();
        assert_eq!(probe_require(&sub.join("m")), Some(sub.join("m.js")));
        assert_eq!(probe_legacy(&sub.join("m")), Some(sub.join("m.js")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn resolve_require_backslash_relative_on_windows() {
        let dir = std::env::temp_dir().join(format!("oam-npm-bslash-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("pkg/lib")).unwrap();
        std::fs::write(dir.join("pkg/util.js"), "").unwrap();
        std::fs::write(dir.join("pkg/lib/helper.js"), "").unwrap();
        let child = dir.join("pkg/lib/child.js");
        std::fs::write(&child, "").unwrap();

        let here = resolve_require(".\\helper", &child).expect("require('.\\\\helper')");
        assert!(here.ends_with("lib/helper.js"), "got {here:?}");
        let up = resolve_require("..\\util", &child).expect("require('..\\\\util')");
        assert!(up.ends_with("pkg/util.js"), "got {up:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_realpaths_symlinked_packages_pnpm_layout() {
        // pnpm shape: node_modules/pkg-a -> .pnpm/pkg-a@1/node_modules/pkg-a,
        // pkg-b only exists as a sibling inside the .pnpm dir. Resolving
        // pkg-a must return its REAL path so pkg-a's own walk finds pkg-b.
        let dir = std::env::temp_dir().join(format!("oam-npm-pnpm-{}", std::process::id()));
        let store_a = dir.join(".pnpm/pkg-a@1/node_modules/pkg-a");
        let store_b = dir.join(".pnpm/pkg-a@1/node_modules/pkg-b");
        std::fs::create_dir_all(&store_a).unwrap();
        std::fs::create_dir_all(&store_b).unwrap();
        for (pkg, name) in [(&store_a, "pkg-a"), (&store_b, "pkg-b")] {
            std::fs::write(
                pkg.join("package.json"),
                serde_json::to_string(&json!({ "name": name, "main": "index.js" })).unwrap(),
            )
            .unwrap();
            std::fs::write(pkg.join("index.js"), "").unwrap();
        }
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        let link = dir.join("node_modules/pkg-a");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&store_a, &link).unwrap();
        let entry = dir.join("entry.js");
        std::fs::write(&entry, "").unwrap();

        let a = resolve_require("pkg-a", &entry).expect("pkg-a resolves via the link");
        let real_a = std::fs::canonicalize(store_a.join("index.js")).unwrap();
        assert_eq!(a, real_a, "resolution must return the realpath");
        // The transitive hop: from pkg-a's real location, pkg-b is a sibling.
        let b = resolve_require("pkg-b", &a).expect("pkg-b resolves from pkg-a's realpath");
        assert!(b.ends_with("pkg-b/index.js"), "got {b:?}");
    }

    #[test]
    fn resolve_bare_require_uses_main_only() {
        let dir = std::env::temp_dir().join(format!("oam-npm-7-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("node_modules/lodash")).unwrap();
        std::fs::write(
            dir.join("node_modules/lodash/package.json"),
            serde_json::to_string(&json!({
                "name": "lodash",
                "main": "main.js",
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("node_modules/lodash/main.js"), "").unwrap();
        let entry = dir.join("entry.cjs");
        std::fs::write(&entry, "").unwrap();
        let resolved = resolve_bare("lodash", &entry, ResolveMode::Require).unwrap();
        assert!(
            resolved.ends_with("node_modules/lodash/main.js"),
            "got {resolved:?}"
        );
    }

    // turndown shape: a dual package with `module: ./x.es.js` (ESM content,
    // but no `type: module` so it CLASSIFIES as CJS) + `main: ./x.cjs.js`.
    // The import-side `module` preference must NOT pick x.es.js (running an
    // ESM file as CJS dies on `export`); it falls through to the CJS main.
    #[test]
    fn import_skips_module_field_when_it_classifies_as_cjs() {
        let dir = std::env::temp_dir().join(format!("oam-npm-dual-cjs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("node_modules/turndownish");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            serde_json::to_string(&json!({
                "name": "turndownish",
                "main": "lib/t.cjs.js",
                "module": "lib/t.es.js",
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::create_dir_all(pkg.join("lib")).unwrap();
        std::fs::write(pkg.join("lib/t.cjs.js"), "module.exports = {};").unwrap();
        std::fs::write(pkg.join("lib/t.es.js"), "export default {};").unwrap();
        let entry = dir.join("entry.ts");
        std::fs::write(&entry, "").unwrap();
        let resolved = resolve_bare("turndownish", &entry, ResolveMode::Import).unwrap();
        assert!(
            resolved.ends_with("lib/t.cjs.js"),
            "module field points at a CJS-classified .es.js -> must fall to CJS main; got {resolved:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The `module`-field ESM preference is preserved where it's VALID: a dual
    // package whose `module` points at a real ESM file (.mjs) still wins over
    // the CJS `main` on the import side (the bundler "better build" intent).
    #[test]
    fn import_prefers_module_field_when_it_is_real_esm() {
        let dir = std::env::temp_dir().join(format!("oam-npm-dual-esm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("node_modules/dualmjs");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            serde_json::to_string(&json!({
                "name": "dualmjs",
                "main": "index.js",
                "module": "index.mjs",
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(pkg.join("index.js"), "module.exports = {};").unwrap();
        std::fs::write(pkg.join("index.mjs"), "export default {};").unwrap();
        let entry = dir.join("entry.ts");
        std::fs::write(&entry, "").unwrap();
        let resolved = resolve_bare("dualmjs", &entry, ResolveMode::Import).unwrap();
        assert!(
            resolved.ends_with("index.mjs"),
            "module field points at real ESM (.mjs) -> must be preferred; got {resolved:?}"
        );
        // Require side ignores `module` entirely (Node parity): uses main.
        let cjs_entry = dir.join("entry.cjs");
        std::fs::write(&cjs_entry, "").unwrap();
        let req = resolve_bare("dualmjs", &cjs_entry, ResolveMode::Require).unwrap();
        assert!(req.ends_with("index.js"), "require uses main; got {req:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn node_prefixed_unknown_is_builtin_error() {
        let dir = std::env::temp_dir().join(format!("oam-npm-8a-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let entry = dir.join("entry.ts");
        std::fs::write(&entry, "").unwrap();
        let err = resolve_bare("node:foo-does-not-exist", &entry, ResolveMode::Import)
            .expect_err("unknown node: prefix must error, not walk node_modules");
        assert_eq!(err.code, "OAM-MOD0006");
        assert!(
            err.message
                .contains("No such built-in module: node:foo-does-not-exist"),
            "message was: {}",
            err.message
        );
    }

    // No internal module is a builtin without --expose-internals, whatever
    // the spelling (node: ERR_UNKNOWN_BUILTIN_MODULE for the prefixed one).
    #[test]
    fn node_prefixed_internal_is_unknown_without_the_flag() {
        if std::env::var("OAM_EXPOSE_INTERNALS").as_deref() == Ok("1") {
            // The flag is process-wide; nothing to assert under it.
            return;
        }
        // A directory of its own: this test removes it, and a parallel test
        // sharing the name could lose its entry file mid-run.
        let dir = std::env::temp_dir().join(format!("oam-npm-8b-internal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let entry = dir.join("entry.ts");
        std::fs::write(&entry, "").unwrap();
        let err = resolve_bare("node:internal/errors", &entry, ResolveMode::Import)
            .expect_err("node:internal/errors is not a builtin without the flag");
        assert_eq!(err.code, "OAM-MOD0006");
        assert!(
            err.message
                .contains("No such built-in module: node:internal/errors"),
            "message was: {}",
            err.message
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sys_resolves_as_a_builtin() {
        // `sys` is node's deprecated (DEP0025) name for `util`, still a
        // builtin in v22.22.2 under both spellings, for require and import:
        // a virtual path the engine fills from the `sys` registry factory,
        // never a package in node_modules.
        let dir = std::env::temp_dir().join(format!("oam-npm-8b-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let entry = dir.join("entry.ts");
        std::fs::write(&entry, "").unwrap();
        for spec in ["sys", "node:sys"] {
            for mode in [ResolveMode::Import, ResolveMode::Require] {
                let got = resolve_bare(spec, &entry, mode).expect(spec);
                assert_eq!(got, PathBuf::from("node:sys"), "{spec}");
            }
        }
    }

    /// A name node has as a builtin is never a package to go and install:
    /// the legacy aliases resolve, and so does a `node:`-only builtin --
    /// while the bare `sqlite` stays an ordinary package name, as in node
    /// (#207). The `_stream_*` aliases node v26 removed are ordinary package
    /// names again, bare, and unknown builtins under `node:`.
    #[test]
    fn node_builtin_aliases_resolve_or_say_what_they_are() {
        let dir = std::env::temp_dir().join(format!("oam-npm-8c-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let entry = dir.join("entry.mjs");
        std::fs::write(&entry, "").unwrap();
        for name in [
            "_http_agent",
            "_http_client",
            "_http_common",
            "_http_incoming",
            "_http_outgoing",
            "_http_server",
            "_tls_common",
            "_tls_wrap",
        ] {
            for spec in [name.to_string(), format!("node:{name}")] {
                let got = resolve_bare(&spec, &entry, ResolveMode::Require).unwrap();
                assert_eq!(got, PathBuf::from(format!("node:{name}")), "{spec}");
            }
        }
        for name in [
            "_stream_readable",
            "_stream_writable",
            "_stream_duplex",
            "_stream_transform",
            "_stream_passthrough",
            "_stream_wrap",
        ] {
            let err = resolve_bare(name, &entry, ResolveMode::Require).expect_err(name);
            assert_eq!(
                err.code, "OAM-MOD0002",
                "{name} is a package: {}",
                err.message
            );
            let spec = format!("node:{name}");
            let err = resolve_bare(&spec, &entry, ResolveMode::Require).expect_err(&spec);
            assert_eq!(err.code, "OAM-MOD0006", "{spec}");
            assert!(
                err.message.contains("No such built-in module"),
                "{spec}: {}",
                err.message
            );
        }
        for spec in [
            "wasi",
            "node:wasi",
            "node:sqlite",
            "node:sea",
            "node:test/reporters",
        ] {
            let err = resolve_bare(spec, &entry, ResolveMode::Import).expect_err(spec);
            assert_eq!(err.code, "OAM-MOD0006", "{spec}");
            assert!(
                err.message
                    .contains("is a Node builtin module that oam does not implement yet"),
                "{spec}: {}",
                err.message
            );
        }
        let err = resolve_bare("sqlite", &entry, ResolveMode::Import).expect_err("no package");
        assert_eq!(
            err.code, "OAM-MOD0002",
            "bare sqlite is a package: {}",
            err.message
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn module_kind_node_modules_boundary() {
        let dir = std::env::temp_dir().join(format!("oam-npm-9-{}", std::process::id()));
        let proj = dir.join("proj");
        std::fs::create_dir_all(proj.join("src")).unwrap();
        std::fs::create_dir_all(proj.join("node_modules/lodash")).unwrap();
        std::fs::write(
            proj.join("package.json"),
            serde_json::to_string(&json!({})).unwrap(),
        )
        .unwrap();
        let inside = proj.join("node_modules/lodash/index.js");
        let outside = proj.join("src/index.js");
        std::fs::write(&inside, "").unwrap();
        std::fs::write(&outside, "").unwrap();
        // A typeless .js is node's to decide by syntax on both sides of the
        // boundary; with no source to read, both are CommonJS.
        assert_eq!(module_kind(&inside), ModuleKind::Cjs);
        assert_eq!(module_kind(&outside), ModuleKind::Cjs);
        assert!(kind_from_syntax(&inside));
        assert!(kind_from_syntax(&outside));
        assert_eq!(package_scope(&outside), Some(proj.join("package.json")));
        // The walk stops at the node_modules directory: lodash has no
        // package.json of its own here, and proj's does not scope it.
        assert_eq!(package_scope(&inside), None);
        // JSX keeps oam's extension policy: ESM outside node_modules (node
        // runs no JSX to follow), CommonJS inside.
        let jsx_inside = proj.join("node_modules/lodash/view.jsx");
        let jsx_outside = proj.join("src/view.jsx");
        assert_eq!(module_kind(&jsx_inside), ModuleKind::Cjs);
        assert_eq!(module_kind(&jsx_outside), ModuleKind::Esm);
        assert!(!kind_from_syntax(&jsx_outside));
    }

    /// node never reads a `package.json` that sits directly in a `node_modules`
    /// directory: `TraverseParent` stops AT the boundary and
    /// `GetPackageScopeConfig` refuses a `/node_modules/package.json` path. The
    /// guard order in `package_scope` is what enforces it, and swapping the two
    /// guards leaves the boundary test above green (it plants the manifest only
    /// in `proj/`), so this pins the behavior on the exact file that regressed.
    #[test]
    fn package_scope_ignores_a_manifest_directly_in_node_modules() {
        let dir = std::env::temp_dir().join(format!("oam-npm-nm1-{}", std::process::id()));
        let nm = dir.join("node_modules");
        std::fs::create_dir_all(&nm).unwrap();
        // A manifest IN node_modules declared CommonJS, the shape that makes a
        // swapped guard misclassify an `export` file as CommonJS.
        std::fs::write(
            nm.join("package.json"),
            serde_json::to_string(&json!({ "type": "commonjs" })).unwrap(),
        )
        .unwrap();
        let dep = nm.join("dep.js");
        std::fs::write(&dep, "export const v = 1;\n").unwrap();
        // No project manifest above, so the walk must find nothing.
        assert_eq!(
            package_scope(&dep),
            None,
            "a package.json directly in node_modules must not scope its files"
        );
        // And the file's kind follows node: decided by syntax (module), not the
        // ignored CommonJS "type".
        assert!(kind_from_syntax(&dep));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The other half of the same guard: a REAL package's own manifest under
    /// `node_modules/pkg/package.json` is still read (node reads it; only the
    /// file literally at `node_modules/package.json` is skipped). A fix that
    /// skipped every manifest under a `node_modules` path would pass the test
    /// above but break package-level `"type"`.
    #[test]
    fn package_scope_reads_a_real_package_manifest_under_node_modules() {
        let dir = std::env::temp_dir().join(format!("oam-npm-nm2-{}", std::process::id()));
        let pkg = dir.join("node_modules").join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            serde_json::to_string(&json!({ "type": "module" })).unwrap(),
        )
        .unwrap();
        let index = pkg.join("index.js");
        std::fs::write(&index, "console.log(typeof require);\n").unwrap();
        assert_eq!(
            package_scope(&index),
            Some(pkg.join("package.json")),
            "a real package's own manifest under node_modules is read"
        );
        assert_eq!(module_kind(&index), ModuleKind::Esm);
        assert!(
            !kind_from_syntax(&index),
            "a declared \"type\" means node never tests the syntax"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The walk STOPS at a `node_modules` directory rather than continuing past
    /// it to an outer manifest: a file directly in `node_modules` (not inside a
    /// package dir) finds no scope even when a project manifest exists directly
    /// above, because node's `TraverseParent` breaks at the boundary instead of
    /// climbing to `dir/package.json`.
    #[test]
    fn package_scope_stops_at_the_node_modules_boundary() {
        let dir = std::env::temp_dir().join(format!("oam-npm-nm3-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        std::fs::write(
            dir.join("package.json"),
            serde_json::to_string(&json!({ "type": "module" })).unwrap(),
        )
        .unwrap();
        let dep = dir.join("node_modules").join("dep.js");
        std::fs::write(&dep, "console.log(typeof require);\n").unwrap();
        assert_eq!(
            package_scope(&dep),
            None,
            "the walk must stop at node_modules, not climb to the project manifest"
        );
        // No scope found, so node decides this typeless .js by its syntax --
        // the walk stopping means the project's "type": "module" does NOT reach
        // a file in node_modules.
        assert!(kind_from_syntax(&dep));
        // A file in the project (outside node_modules) still finds the manifest.
        let src = dir.join("src").join("app.js");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(&src, "").unwrap();
        assert_eq!(package_scope(&src), Some(dir.join("package.json")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kind_from_syntax_follows_the_package_type() {
        let dir = std::env::temp_dir().join(format!("oam-npm-9b-{}", std::process::id()));
        for (sub, manifest) in [
            ("module", Some(json!({ "type": "module" }))),
            ("commonjs", Some(json!({ "type": "commonjs" }))),
            // node reads a "type" it does not know as none.
            ("odd", Some(json!({ "type": "cjs" }))),
            ("typeless", Some(json!({ "name": "t" }))),
        ] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
            if let Some(manifest) = manifest {
                std::fs::write(
                    dir.join(sub).join("package.json"),
                    serde_json::to_string(&manifest).unwrap(),
                )
                .unwrap();
            }
        }
        assert!(!kind_from_syntax(&dir.join("module/a.js")));
        assert!(!kind_from_syntax(&dir.join("commonjs/a.js")));
        assert!(kind_from_syntax(&dir.join("odd/a.js")));
        assert!(kind_from_syntax(&dir.join("typeless/a.js")));
        assert!(kind_from_syntax(&dir.join("typeless/bin")));
        for fixed in [
            "a.mjs", "a.cjs", "a.ts", "a.tsx", "a.mts", "a.cts", "a.json", "a.node",
        ] {
            assert!(
                !kind_from_syntax(&dir.join("typeless").join(fixed)),
                "{fixed}"
            );
        }
        assert_eq!(module_kind(&dir.join("odd/a.js")), ModuleKind::Cjs);
        assert_eq!(module_kind(&dir.join("module/a.js")), ModuleKind::Esm);
        // An unknown "type" is none for a .jsx too: a project .jsx stays ESM,
        // as it does with no "type" at all; only "commonjs" pins it to CJS.
        assert_eq!(module_kind(&dir.join("odd/a.jsx")), ModuleKind::Esm);
        assert_eq!(module_kind(&dir.join("typeless/a.jsx")), ModuleKind::Esm);
        assert_eq!(module_kind(&dir.join("commonjs/a.jsx")), ModuleKind::Cjs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn module_kind_type_commonjs_is_cjs() {
        let dir = std::env::temp_dir().join(format!("oam-npm-10-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            serde_json::to_string(&json!({ "type": "commonjs" })).unwrap(),
        )
        .unwrap();
        let index = dir.join("index.js");
        std::fs::write(&index, "").unwrap();
        assert_eq!(module_kind(&index), ModuleKind::Cjs);
    }

    #[test]
    fn resolve_require_bare_uses_tsconfig_paths() {
        // `resolve_require` consults tsconfig paths before the node_modules
        // walk (mirroring `resolve_import`). Note the require-side probe is
        // `probe_require` — exact, .js, .json, .node — so we plant a .js
        // target here, not .ts. (`resolve_import` would probe .ts as well.)
        let dir = std::env::temp_dir().join(format!("oam-npm-11-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("tsconfig.json"),
            r#"{ "compilerOptions": { "paths": { "@lib/*": ["src/*"] } } }"#,
        )
        .unwrap();
        std::fs::write(dir.join("src/util.js"), "").unwrap();
        let entry = dir.join("entry.cjs");
        std::fs::write(&entry, "").unwrap();
        let resolved = resolve_require("@lib/util", &entry).unwrap();
        assert!(resolved.ends_with("src/util.js"), "got {resolved:?}");
    }

    /// A catch-all `"*"` paths pattern must not shadow builtins on the
    /// require side. The import side always checked builtins first; require
    /// consulted paths first, so `require('fs')` returned shim/fs.js (and
    /// `require.resolve('fs')` its path) while `import 'fs'` returned the
    /// builtin -- two identities for 'fs' in one run.
    #[test]
    fn resolve_require_builtins_bypass_catch_all_tsconfig_paths() {
        let dir = std::env::temp_dir().join(format!("oam-npm-12-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("shim")).unwrap();
        std::fs::write(
            dir.join("tsconfig.json"),
            r#"{ "compilerOptions": { "paths": { "*": ["./shim/*"], "fs": ["./shim/fs.js"] } } }"#,
        )
        .unwrap();
        std::fs::write(dir.join("shim/fs.js"), "module.exports = { shim: true };").unwrap();
        std::fs::write(dir.join("shim/util.js"), "module.exports = { shim: true };").unwrap();
        std::fs::write(dir.join("shim/lodash.js"), "module.exports = 'shimmed';").unwrap();
        let entry = dir.join("entry.cjs");
        std::fs::write(&entry, "").unwrap();

        for builtin in ["fs", "node:fs", "util", "fs/promises"] {
            let resolved =
                resolve_require(builtin, &entry).unwrap_or_else(|e| panic!("{builtin}: {e:?}"));
            let expected = format!("node:{}", builtin.trim_start_matches("node:"));
            assert_eq!(
                resolved,
                PathBuf::from(&expected),
                "{builtin} must resolve to the builtin, never the paths shim"
            );
        }
        // Non-builtins still honor the catch-all pattern.
        let shimmed = resolve_require("lodash", &entry).expect("lodash via paths");
        assert!(shimmed.ends_with("shim/lodash.js"), "got {shimmed:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A matching condition whose nested target matches nothing is not the
    /// end of the search: node's PACKAGE_TARGET_RESOLVE goes on to the next
    /// key (measured on node v22.22.2: the first map loads `./i.cjs` under
    /// require() and `./n.mjs` under import). Only an explicit null stops it.
    #[test]
    fn exports_conditions_fall_through_a_nested_branch_that_matches_nothing() {
        let nested = json!({ "node": { "import": "./n.mjs" }, "default": "./i.cjs" });
        assert_eq!(
            exports_resolve(&nested, ".", REQUIRE).ok().unwrap(),
            "./i.cjs"
        );
        assert_eq!(
            exports_resolve(&nested, ".", IMPORT).ok().unwrap(),
            "./n.mjs"
        );
        // A fallback array with no usable entry is "no match" too, so the
        // enclosing conditions object continues to `default`.
        let nested_array = json!({
            ".": { "node": [{ "browser": "./b.js" }], "default": "./d.js" }
        });
        assert_eq!(
            exports_resolve(&nested_array, ".", REQUIRE).ok().unwrap(),
            "./d.js"
        );
        // An explicit null under a matching condition blocks the subpath:
        // `default` is not consulted.
        let blocked = json!({ "node": null, "default": "./i.cjs" });
        assert!(matches!(
            exports_resolve(&blocked, ".", REQUIRE),
            Err(ExportsError::NotExported)
        ));
        // Nothing matches at any level: not exported.
        let none = json!({ "node": { "import": "./n.mjs" } });
        assert!(matches!(
            exports_resolve(&none, ".", REQUIRE),
            Err(ExportsError::NotExported)
        ));
        // A fallback array whose last failing entry is an invalid target
        // reports that, as node does.
        let invalid_last = json!({ "#arr": [{ "browser": "./b.js" }, "../bad.js"] });
        assert!(matches!(
            exports_resolve(&invalid_last, "#arr", IMPORT),
            Err(ExportsError::InvalidTarget(_))
        ));
    }

    /// `imports` -- unlike `exports` -- may map a '#' name to another package.
    /// The target string comes back as written (with the wildcard filled in)
    /// for the caller to resolve from the package root. Relative-upward,
    /// absolute and URL-shaped targets stay invalid, as in node v22.22.2
    /// (`"#x": "node:fs"` is ERR_INVALID_PACKAGE_TARGET there).
    #[test]
    fn imports_accept_bare_package_targets_and_exports_do_not() {
        let imports = json!({
            "#dep": "dep",
            "#scoped": "@scope/dep/sub.js",
            "#w/*": "dep/*",
            "#cond": { "node": "dep-node", "default": "./shim.js" },
            "#url": "node:fs",
            "#up": "../x.js",
            "#abs": "/x.js",
            "#empty": "",
        });
        assert_eq!(
            exports_resolve(&imports, "#dep", IMPORT).ok().unwrap(),
            "dep"
        );
        assert_eq!(
            exports_resolve(&imports, "#scoped", IMPORT).ok().unwrap(),
            "@scope/dep/sub.js"
        );
        assert_eq!(
            exports_resolve(&imports, "#w/s.js", REQUIRE).ok().unwrap(),
            "dep/s.js"
        );
        assert_eq!(
            exports_resolve(&imports, "#cond", IMPORT).ok().unwrap(),
            "dep-node"
        );
        for invalid in ["#url", "#up", "#abs", "#empty"] {
            assert!(
                matches!(
                    exports_resolve(&imports, invalid, IMPORT),
                    Err(ExportsError::InvalidTarget(_))
                ),
                "{invalid}"
            );
        }
        // The same string in `exports` is an invalid target.
        let exports = json!({ ".": "dep" });
        assert!(matches!(
            exports_resolve(&exports, ".", IMPORT),
            Err(ExportsError::InvalidTarget(_))
        ));
    }

    #[test]
    fn subpath_import_with_a_bare_target_resolves_through_node_modules() {
        let dir = std::env::temp_dir().join(format!("oam-npm-impbare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dep = dir.join("node_modules/dep");
        std::fs::create_dir_all(&dep).unwrap();
        std::fs::write(
            dep.join("package.json"),
            serde_json::to_string(&json!({ "name": "dep", "main": "index.js" })).unwrap(),
        )
        .unwrap();
        std::fs::write(dep.join("index.js"), "module.exports = 'dep';").unwrap();
        std::fs::write(dep.join("s.js"), "module.exports = 'sub';").unwrap();
        std::fs::write(
            dir.join("package.json"),
            serde_json::to_string(&json!({
                "name": "app",
                "imports": {
                    "#dep": "dep",
                    "#w/*": "dep/*",
                    "#fs": "fs",
                    "#self": "#dep",
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let referrer = dir.join("src/entry.js");
        std::fs::write(&referrer, "").unwrap();

        for mode in [ResolveMode::Import, ResolveMode::Require] {
            let main = resolve_bare("#dep", &referrer, mode).expect("#dep -> dep");
            assert!(main.ends_with("node_modules/dep/index.js"), "got {main:?}");
            let sub = resolve_bare("#w/s.js", &referrer, mode).expect("#w/s.js -> dep/s.js");
            assert!(sub.ends_with("node_modules/dep/s.js"), "got {sub:?}");
            // A bare builtin name is a package target like any other, and
            // the resolver answers `node:fs` in both modes -- as node
            // v22.22.2's does. What differs is the loader on top: `import`
            // loads the builtin, while require() cannot turn the `node:`
            // URL into a path and throws ERR_INVALID_URL_SCHEME. That
            // refusal lives with require() (oam_engine's
            // `resolve_require_or_throw`; e2e
            // `subpath_import_of_a_builtin_loads_for_import_and_throws_for_require`),
            // not here.
            let builtin = resolve_bare("#fs", &referrer, mode).expect("#fs -> fs");
            assert_eq!(builtin, PathBuf::from("node:fs"));
            // A '#' target is a package name, never a second imports lookup.
            let err = resolve_bare("#self", &referrer, mode).expect_err("#self");
            assert_eq!(err.code, "OAM-MOD0002", "{err:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// require() of a package WITHOUT an `exports` map tries each
    /// node_modules directory up the tree (node's LOAD_NODE_MODULES), so a
    /// file missing from the nearest copy is found in an outer one, and a
    /// plain `node_modules/name.js` file is a module. An import does neither,
    /// and an `exports` map makes the nearest package final for both
    /// (measured on node v22.22.2).
    #[test]
    fn require_walk_continues_past_a_package_without_the_file() {
        let dir = std::env::temp_dir().join(format!("oam-npm-reqwalk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let outer = dir.join("node_modules/foo");
        let inner = dir.join("a/node_modules/foo");
        std::fs::create_dir_all(outer.join("lib")).unwrap();
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(outer.join("lib/x.js"), "module.exports = 'outer';").unwrap();
        std::fs::write(inner.join("package.json"), r#"{"name":"foo"}"#).unwrap();
        std::fs::write(
            dir.join("node_modules/plain.js"),
            "module.exports = 'plain';",
        )
        .unwrap();
        // A nearer copy WITH an exports map: nothing above it is consulted.
        let sealed_outer = dir.join("node_modules/sealed");
        let sealed_inner = dir.join("a/node_modules/sealed");
        std::fs::create_dir_all(sealed_outer.join("lib")).unwrap();
        std::fs::create_dir_all(&sealed_inner).unwrap();
        std::fs::write(sealed_outer.join("lib/x.js"), "").unwrap();
        std::fs::write(
            sealed_inner.join("package.json"),
            r#"{"name":"sealed","exports":{".":"./index.js"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        let referrer = dir.join("a/b/r.cjs");
        std::fs::write(&referrer, "").unwrap();

        let found = resolve_bare("foo/lib/x", &referrer, ResolveMode::Require)
            .expect("the outer copy has lib/x.js");
        assert!(
            found.starts_with(dir.join("node_modules")) && found.ends_with("foo/lib/x.js"),
            "got {found:?}"
        );
        let plain = resolve_bare("plain", &referrer, ResolveMode::Require)
            .expect("node_modules/plain.js is a module to require()");
        assert!(plain.ends_with("node_modules/plain.js"), "got {plain:?}");

        // Neither copy has an entry point: the failure is the nearest one's.
        let err = resolve_bare("foo", &referrer, ResolveMode::Require).expect_err("no entry");
        assert_eq!(err.code, "OAM-MOD0002", "{err:?}");
        assert!(
            err.message.contains("has no resolvable entry"),
            "{}",
            err.message
        );

        // An import stops at the first package directory, and never takes a
        // plain file for a package.
        let err = resolve_bare("foo/lib/x.js", &referrer, ResolveMode::Import)
            .expect_err("import does not walk past the nearest package");
        assert_eq!(err.code, "OAM-MOD0002", "{err:?}");
        let err = resolve_bare("plain", &referrer, ResolveMode::Import)
            .expect_err("import takes no plain file");
        assert_eq!(err.code, "OAM-MOD0002", "{err:?}");

        // exports map: the nearest package answers, for require() too.
        let err = resolve_bare("sealed/lib/x.js", &referrer, ResolveMode::Require)
            .expect_err("the exports map does not allow the subpath");
        assert_eq!(err.code, "OAM-MOD0007", "{err:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `"exports": null` is a package without an exports map (node tests
    /// `exports != null`): its main and its subpaths resolve the legacy way.
    #[test]
    fn a_null_exports_field_is_no_exports_map() {
        let dir = std::env::temp_dir().join(format!("oam-npm-expnull-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("node_modules/en");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"en","exports":null,"main":"m.js"}"#,
        )
        .unwrap();
        std::fs::write(pkg.join("m.js"), "module.exports = 1;").unwrap();
        let referrer = dir.join("entry.js");
        std::fs::write(&referrer, "").unwrap();
        for mode in [ResolveMode::Import, ResolveMode::Require] {
            for specifier in ["en", "en/m.js"] {
                let found = resolve_bare(specifier, &referrer, mode).expect(specifier);
                assert!(found.ends_with("node_modules/en/m.js"), "got {found:?}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
