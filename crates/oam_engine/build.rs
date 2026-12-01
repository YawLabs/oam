//! Build-time startup-snapshot generation (plan §2.4, stage one).
//!
//! Evaluates js/bootstrap.js into a fresh V8 context and serializes the
//! heap (FunctionCodeHandling::Keep — compiled code travels too), so
//! JsRuntime::new() deserializes a ready context instead of parsing and
//! evaluating JS at every startup. The snapshotted context contains ONLY
//! pure JS (bootstrap looks __oam up at call time); native bindings are
//! installed after restore, which keeps external-reference bookkeeping out
//! of the blob entirely. The win grows as js/ grows (ECMA-429 surface,
//! node: shims land here).

/// Real dependency versions for `process.versions`, read from the workspace
/// lockfile at build time so the published numbers can never drift from what
/// is actually linked. A missing crate is a BUILD error, not a silent
/// absence: dropping a dependency must consciously update this list. Only
/// libraries oam genuinely ships are listed -- Node's dependency names (uv,
/// openssl, llhttp, ares, napi, modules, ...) are deliberately never
/// published for software that is not in the binary
/// (docs/node-divergences.md divergence 1).
fn dep_versions_json() -> String {
    // (process.versions key, Cargo.lock package name), alphabetical by key.
    const DEPS: &[(&str, &str)] = &[
        ("brotli", "brotli"),
        ("flate2", "flate2"),
        ("h2", "h2"),
        ("hickory", "hickory-resolver"),
        ("hyper", "hyper"),
        ("oxc", "oxc_parser"),
        ("reqwest", "reqwest"),
        ("ring", "ring"),
        ("rustls", "rustls"),
        ("tokio", "tokio"),
        ("url", "url"),
    ];
    let lock_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock");
    println!("cargo:rerun-if-changed={}", lock_path.display());
    let lock = std::fs::read_to_string(&lock_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", lock_path.display()));
    let mut entries: Vec<(String, String)> = Vec::new();
    for (key, package) in DEPS {
        let versions = lock_package_versions(&lock, package);
        let version = match versions.as_slice() {
            [one] => one.clone(),
            [] => panic!(
                "{package} not found in Cargo.lock -- process.versions.{key} would go stale; \
                 update DEPS in oam_engine/build.rs to match the real dependency set"
            ),
            many => panic!(
                "{package} appears {} times in Cargo.lock ({many:?}) -- process.versions.{key} \
                 would be ambiguous; deduplicate the dependency or pick explicitly in build.rs",
                many.len()
            ),
        };
        entries.push((key.to_string(), version));
    }
    entries.extend(icu_versions());
    entries.push(ada_version(&lock));
    entries.push(zstd_version(&lock));
    entries.sort();
    let mut json = String::from("{");
    for (i, (key, version)) in entries.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&format!("\"{key}\":\"{version}\""));
    }
    json.push('}');
    json
}

/// `icu` and `unicode` for process.versions, published by the binding crate
/// itself: oam_v8 declares `links = "oam_v8"` and its build script emits
/// `cargo:icu_version` / `cargo:unicode_version`, read from `U_ICU_VERSION`
/// (unicode/uvernum.h) and `U_UNICODE_VERSION` (unicode/uchar.h) of the
/// third_party/icu checkout V8 -- and so the linked static library and its
/// ICU data -- is built from ("77.1", "16.0"). Cargo hands that metadata to
/// this build script as `DEP_OAM_V8_ICU_VERSION` / `DEP_OAM_V8_UNICODE_VERSION`
/// through oam_engine's normal `[dependencies]` edge on oam_v8 (cargo passes
/// links metadata only to direct dependents, and not over the
/// `[build-dependencies]` edge, which feeds the snapshot). Nothing is hardcoded and
/// nothing depends on where cargo unpacked the binding crate (registry, git
/// checkout, path or vendor dir): the previous probe read the headers out of
/// `$CARGO_HOME/registry/src/*/v8-<ver>`, which a git or path dependency is
/// not. The binding crate's build script fails when the ICU headers are
/// absent, and a missing or malformed value fails here: neither guesses.
///
/// CLDR and tzdata versions live in ICU *data* the binding does not expose
/// a version for, so they are deliberately NOT published: printing a guessed
/// version would be fabrication.
fn icu_versions() -> Vec<(String, String)> {
    [
        ("icu", "DEP_OAM_V8_ICU_VERSION"),
        ("unicode", "DEP_OAM_V8_UNICODE_VERSION"),
    ]
    .into_iter()
    .map(|(key, var)| {
        println!("cargo:rerun-if-env-changed={var}");
        let value = std::env::var(var).unwrap_or_else(|e| {
            panic!(
                "process.versions.{key}: {var} is not set ({e}) -- the binding crate \
                 (oam_v8, links = \"oam_v8\") must publish it from its ICU headers; \
                 do NOT hardcode a version string"
            )
        });
        assert!(
            value.contains('.')
                && value
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())),
            "process.versions.{key}: {var} is {value:?}, not a dotted version"
        );
        (key.to_string(), value)
    })
    .collect()
}

/// `ada` for process.versions. Unlike the rest of Node's dependency names,
/// this one is NOT a library oam lacks: oam parses every URL with ada -- the
/// same C++ WHATWG parser node reports under this key, doing the same job
/// (`ada_url::Url::parse` in oam_engine's node_ops.rs / ops.rs). Withholding
/// it was as inaccurate as publishing `uv` would be, just in the other
/// direction.
///
/// The value is the version of the VENDORED C++ ada, read from the pinned
/// `ada-url` crate's own `deps/ada.h` -- not the Rust binding crate's version,
/// which moves independently and would put a number under a name node already
/// owns that means something else. Same provenance rule as `icu_versions`
/// above. Known limitation: `crate_src_dir` looks under
/// `$CARGO_HOME/registry/src`, so a cargo-vendor / offline build fails loudly
/// here. No such build leg exists today; if one ever does, teach the lookup
/// the vendor-dir layout -- do NOT respond by hardcoding a version string.
fn ada_version(lock: &str) -> (String, String) {
    let crate_version = match lock_package_versions(lock, "ada-url").as_slice() {
        [one] => one.clone(),
        other => panic!("expected exactly one ada-url crate in Cargo.lock, found {other:?}"),
    };
    let src = crate_src_dir(&format!("ada-url-{crate_version}")).unwrap_or_else(|registry_src| {
        panic!(
            "ada-url-{crate_version} not found under {} -- cannot verify the \
             linked ada version; if the registry layout changed, update crate_src_dir() \
             (do NOT hardcode a version string)",
            registry_src.display()
        )
    });
    (
        "ada".to_string(),
        header_define(&src.join("deps").join("ada.h"), "ADA_VERSION"),
    )
}

/// `zstd` for process.versions: node's own key for the libzstd it links, and
/// oam links libzstd too (node:zlib's zstd engine, oam_core/src/zstd.rs), so
/// withholding it would be as wrong as publishing a library oam lacks.
///
/// The value is the version of the VENDORED C libzstd, read from the pinned
/// `zstd-sys` crate's own `zstd/lib/zstd.h` (ZSTD_VERSION_MAJOR/MINOR/RELEASE),
/// not the binding crate's version -- the same rule, and the same
/// registry-layout limitation, as `ada_version` above.
fn zstd_version(lock: &str) -> (String, String) {
    let crate_version = match lock_package_versions(lock, "zstd-sys").as_slice() {
        [one] => one.clone(),
        other => panic!("expected exactly one zstd-sys crate in Cargo.lock, found {other:?}"),
    };
    let src = crate_src_dir(&format!("zstd-sys-{crate_version}")).unwrap_or_else(|registry_src| {
        panic!(
            "zstd-sys-{crate_version} not found under {} -- cannot verify the \
             linked libzstd version; if the registry layout changed, update crate_src_dir() \
             (do NOT hardcode a version string)",
            registry_src.display()
        )
    });
    let header = src.join("zstd").join("lib").join("zstd.h");
    let text = std::fs::read_to_string(&header)
        .unwrap_or_else(|e| panic!("read {}: {e}", header.display()));
    let part = |name: &str| -> String {
        let needle = format!("#define {name} ");
        text.lines()
            .find_map(|line| line.strip_prefix(&needle))
            .map(|rest| rest.trim().to_string())
            .filter(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
            .unwrap_or_else(|| panic!("{name} not found in {}", header.display()))
    };
    (
        "zstd".to_string(),
        format!(
            "{}.{}.{}",
            part("ZSTD_VERSION_MAJOR"),
            part("ZSTD_VERSION_MINOR"),
            part("ZSTD_VERSION_RELEASE")
        ),
    )
}

/// The unpacked source directory of a pinned crate inside the cargo registry,
/// e.g. `ada-url-3.4.5`. Shared by the build-time version probes (ada-url,
/// zstd-sys) that must read a vendored C header
/// rather than the lockfile.
///
/// On a miss the `Err` carries the `registry/src` root that was searched, so
/// every caller's panic can name the directory it actually looked in instead
/// of leaving the reader to guess where to check.
fn crate_src_dir(dir_name: &str) -> Result<std::path::PathBuf, std::path::PathBuf> {
    let cargo_home = std::env::var("CARGO_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            #[allow(deprecated)] // build script, host-only; home_dir is fine here
            std::env::home_dir()
                .expect("neither CARGO_HOME nor a home directory is set")
                .join(".cargo")
        });
    let registry_src = cargo_home.join("registry").join("src");
    let found = std::fs::read_dir(&registry_src)
        .unwrap_or_else(|e| panic!("read {}: {e}", registry_src.display()))
        .flatten()
        .map(|entry| entry.path().join(dir_name))
        .find(|candidate| candidate.is_dir());
    found.ok_or(registry_src)
}

/// Value of `#define <name> "<value>"` in a C header, or panic.
fn header_define(path: &std::path::Path, name: &str) -> String {
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let needle = format!("#define {name} \"");
    text.lines()
        .find_map(|line| {
            line.strip_prefix(&needle)
                .and_then(|rest| rest.split('"').next())
                .map(str::to_string)
        })
        .unwrap_or_else(|| panic!("{name} not found in {}", path.display()))
}

/// Every version of `package` pinned in the lockfile text (lockfile v3/v4
/// shape: a `[[package]]` block with `name = "..."` then `version = "..."`).
fn lock_package_versions(lock: &str, package: &str) -> Vec<String> {
    let needle = format!("name = \"{package}\"");
    let mut versions = Vec::new();
    let mut lines = lock.lines();
    while let Some(line) = lines.next() {
        if line.trim() != needle {
            continue;
        }
        for follow in lines.by_ref() {
            let follow = follow.trim();
            if let Some(v) = follow.strip_prefix("version = \"") {
                versions.push(v.trim_end_matches('"').to_string());
                break;
            }
            if follow.starts_with("[[") {
                break;
            }
        }
    }
    versions
}

/// Index of the runtime context inside the snapshot blob. Mirrored by
/// `oam_engine::RUNTIME_CONTEXT_INDEX`; the two must not drift.
const RUNTIME_CONTEXT_INDEX: usize = 0;

/// The name a builtin script reports in stack traces.
///
/// Every one of these used to compile with NO ScriptOrigin, so the whole
/// runtime -- assert, util, streams, the compat layer -- surfaced in traces as
/// `<anonymous>:10206`, which tells a reader nothing and cannot be opened.
///
/// A module vendored from node's lib/, or one implementing a node internal
/// under node's own id, reports that id: the name resolves to a real entry in
/// the builtin registry, so the frame points at the module it says it does.
/// Everything else is oam's own and says so.
fn origin_name(path: &str, wrap: Option<&str>) -> String {
    if let Some(id) = wrap {
        return format!("node:{id}");
    }
    let relative = path
        .replace(std::path::MAIN_SEPARATOR, "/")
        .rsplit_once("/js/")
        .map(|(_, rest)| rest.to_string())
        .unwrap_or_else(|| path.to_string());
    match relative.strip_prefix("internal/") {
        Some(rest) => format!("node:internal/{}", rest.trim_end_matches(".js")),
        None => format!("oam:{relative}"),
    }
}

/// The Node release oam claims to be (process.version, process.release.lts,
/// napi_get_node_version) is the parity target pinned in `.node-version` --
/// the same file the conformance oracle is held to (xtask/src/node_pin.rs,
/// scripts/lib/node-pin.sh), so the claim cannot drift from the target the
/// way a hand-written literal did (v22.16.0 in JS and 22.0.0 in N-API while
/// the pin said 22.23.5). Same parse rule as those two: exactly one
/// MAJOR.MINOR.PATCH, optional leading `v`, surrounding whitespace only.
fn emit_node_target() {
    let pin_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.node-version");
    println!("cargo:rerun-if-changed={}", pin_path.display());
    let text = std::fs::read_to_string(&pin_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", pin_path.display()));
    let trimmed = text.trim();
    let bare = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let parts: Vec<&str> = bare.split('.').collect();
    let well_formed = parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 9 && p.bytes().all(|b| b.is_ascii_digit()));
    assert!(
        well_formed,
        "{} must hold exactly one MAJOR.MINOR.PATCH version, got {trimmed:?}",
        pin_path.display()
    );
    let major: u32 = parts[0].parse().expect("at most 9 digits fits u32");
    // process.release.lts: the codename of the LTS line, measured on the
    // release itself (`node -p process.release.lts`). Only even majors become
    // LTS; a major missing here fails the build so a bump has to look the
    // codename up rather than inherit the previous line's.
    let lts = match major {
        22 => "Jod",
        24 => "Krypton",
        26 => "Lithium",
        other => panic!(
            "no LTS codename recorded for Node {other} in oam_engine/build.rs \
             emit_node_target -- add it (from `node -p process.release.lts` on the \
             pinned release) or pin an LTS release"
        ),
    };
    println!("cargo:rustc-env=OAM_NODE_VERSION={bare}");
    println!("cargo:rustc-env=OAM_NODE_VERSION_MAJOR={}", parts[0]);
    println!("cargo:rustc-env=OAM_NODE_VERSION_MINOR={}", parts[1]);
    println!("cargo:rustc-env=OAM_NODE_VERSION_PATCH={}", parts[2]);
    println!("cargo:rustc-env=OAM_NODE_LTS={lts}");
}

/// The shim ids loader-prelude.js defines inline: the string literal of every
/// `d("<id>"` call whose `d` is not the tail of a longer identifier.
fn prelude_define_ids(src: &str) -> std::collections::HashSet<&str> {
    const NEEDLE: &str = "d(\"";
    let mut ids = std::collections::HashSet::new();
    let mut from = 0;
    while let Some(rel) = src[from..].find(NEEDLE) {
        let pos = from + rel;
        from = pos + NEEDLE.len();
        let standalone = src[..pos]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '$' || c == '.'));
        if !standalone {
            continue;
        }
        if let Some(end) = src[from..].find('"') {
            ids.insert(&src[from..from + end]);
        }
    }
    ids
}

fn main() {
    println!("cargo:rustc-env=OAM_DEP_VERSIONS={}", dep_versions_json());
    emit_node_target();

    // V8 snapshots are architecture-specific, and this build script runs on
    // the HOST: cross-compiling would silently embed a host-arch blob that
    // crashes the target binary at first isolate creation. Fail loudly until
    // target-arch snapshot generation is implemented (the `oam compile`
    // cross-target workstream owns that).
    //
    // The guard compares the ARCHITECTURE only, not the full triple: a
    // same-arch cross-OS or cross-libc target (x86_64 linux -> x86_64
    // windows, gnu -> musl) passes it and would embed a blob from a
    // differently configured host V8. No release leg does that today (every
    // leg builds natively, and the Rosetta x86_64-apple-darwin leg's host
    // toolchain is x86_64 too). Widening the test to TARGET != HOST would
    // close that gap but also refuse a same-arch `cargo check` / `clippy
    // --target <other-os triple>` run, which links nothing and passes today.
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if target_arch != std::env::consts::ARCH {
        panic!(
            "oam cross-compilation is not supported yet: the startup snapshot \
             must be generated on the target architecture (host arch: {}, target arch: {})",
            std::env::consts::ARCH,
            target_arch
        );
    }

    // Evaluated in order: web surface first, then the node: compat layer
    // (node_compat.js installs Buffer/TextEncoder globals and the builtin
    // factory registry -- all pure JS, natives looked up at call time),
    // then the test runner (registers the oam:test factory on that
    // registry, so it must come after node_compat), then the permissions
    // module (registers oam:permissions factory, also after node_compat).
    //
    // Entries with Some(specifier) are the vendored Node streams port
    // (docs/design/streams-port.md section 3.2): their bodies are evaluated
    // wrapped in `globalThis.__oamVendor.define(specifier, function (require,
    // module, exports, process, primordials) { <verbatim body> })`, keyed on
    // Node's own specifier strings so the upstream files run byte-identical
    // (zero path rewrites). define() only STORES the factory at snapshot
    // time; bodies execute at the first runtime require. The loader prelude
    // must precede every define; vendored order past that is cosmetic (kept
    // in dependency order for readability).
    let js_files: &[(&str, Option<&str>)] = &[
        (
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../js/bootstrap.js"),
            None,
        ),
        // import()'s loader chain: a factory the runtime calls once at
        // construction (modules::install_dynamic_import).
        (
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../js/esm_loader.js"),
            None,
        ),
        // Before node_compat.js, which picks the factory up off globalThis.
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/internal/process/per_thread.js"
            ),
            None,
        ),
        (
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../js/node_compat.js"),
            None,
        ),
        // Vendored streams port: loader + primordials run as plain scripts...
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/oam-shims/loader-prelude.js"
            ),
            None,
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/oam-shims/primordials.js"
            ),
            None,
        ),
        // ...shims + upstream bodies are define()d under Node's specifiers.
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/oam-shims/errors.js"
            ),
            Some("internal/errors"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/oam-shims/validators.js"
            ),
            Some("internal/validators"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/oam-shims/util.js"
            ),
            Some("internal/util"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/fixed_queue.js"
            ),
            Some("internal/fixed_queue"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/utils.js"
            ),
            Some("internal/streams/utils"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/state.js"
            ),
            Some("internal/streams/state"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/legacy.js"
            ),
            Some("internal/streams/legacy"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/from.js"
            ),
            Some("internal/streams/from"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/destroy.js"
            ),
            Some("internal/streams/destroy"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/end-of-stream.js"
            ),
            Some("internal/streams/end-of-stream"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/add-abort-signal.js"
            ),
            Some("internal/streams/add-abort-signal"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/readable.js"
            ),
            Some("internal/streams/readable"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/writable.js"
            ),
            Some("internal/streams/writable"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/duplex.js"
            ),
            Some("internal/streams/duplex"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/transform.js"
            ),
            Some("internal/streams/transform"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/passthrough.js"
            ),
            Some("internal/streams/passthrough"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/duplexify.js"
            ),
            Some("internal/streams/duplexify"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/duplexpair.js"
            ),
            Some("internal/streams/duplexpair"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/pipeline.js"
            ),
            Some("internal/streams/pipeline"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/compose.js"
            ),
            Some("internal/streams/compose"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/internal/streams/operators.js"
            ),
            Some("internal/streams/operators"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/stream.js"
            ),
            Some("stream"),
        ),
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/node-streams/stream/promises.js"
            ),
            Some("stream/promises"),
        ),
        // seal.js: closes __oamVendor.define and freezes the registry -- MUST
        // stay the last define-emitting entry of the vendor block.
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/oam-shims/seal.js"
            ),
            None,
        ),
        // register.js: installs the vendored Node v26 port as THE stream
        // factories (slices 3+5; the legacy streams and OAM_LEGACY_STREAMS
        // switch are gone). After seal (it only assigns __oamNode
        // factories), before everything that may consume streams.
        (
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../js/vendor/oam-shims/register.js"
            ),
            None,
        ),
        // streams.js: TextDecoderStream needs node_compat's TextDecoder.
        (
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../js/streams.js"),
            None,
        ),
        (
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../js/test_runner.js"),
            None,
        ),
        // permissions.js: oam:permissions factory (after node_compat).
        (
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../js/permissions.js"),
            None,
        ),
        // ai.js: oam:ai factory (SSE parser, streaming chat, tool-use loop).
        (concat!(env!("CARGO_MANIFEST_DIR"), "/../../js/ai.js"), None),
        // mcp.js: oam:mcp factory (MCP server primitives, JSON-RPC, transports).
        (
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../js/mcp.js"),
            None,
        ),
        // undici.js: native undici-API shim (fetch/request/Agent/dispatchers)
        // shadowing the npm package; backed by oam's fetch.
        (
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../js/undici.js"),
            None,
        ),
    ];
    // Require-closure check: every require('...') string literal inside a
    // wrapped vendored body must resolve at runtime -- to another define()d
    // specifier, one of loader-prelude's inline shim ids, or a public builtin
    // the __oamNode fallback serves. Without this, a re-vendor that adds a
    // new upstream require (or a new file missing from the list above) builds
    // green and fails only at first runtime require, with a misleading
    // builtin-registry error.
    let defined: std::collections::HashSet<&str> =
        js_files.iter().filter_map(|(_, wrap)| *wrap).collect();
    // Required by v26 readable.js only behind
    // getOptionValue('--experimental-stream-iter'), which the internal/options
    // shim answers false: never loaded, deliberately not vendored (UPSTREAM).
    let flag_gated_absent = [
        "internal/streams/iter/classic",
        "internal/streams/iter/types",
    ];
    // The inline shim ids are read out of loader-prelude.js itself (its
    // `d("<id>", ...)` calls, `d` being its alias for vendor.define), so
    // removing or renaming a shim there fails this check instead of leaving a
    // stale hand-copied id accepted here. Only the public fallback ids -- the
    // builtins vendorRequire hands to __oamNode -- are listed by hand.
    let prelude_path = js_files
        .iter()
        .map(|(path, _)| *path)
        .find(|path| path.ends_with("/oam-shims/loader-prelude.js"))
        .expect("loader-prelude.js is in js_files");
    let prelude_src =
        std::fs::read_to_string(prelude_path).unwrap_or_else(|e| panic!("{prelude_path}: {e}"));
    let prelude_inline = prelude_define_ids(&prelude_src);
    assert!(
        !prelude_inline.is_empty(),
        "{prelude_path}: found no `d(\"<id>\", ...)` shim defines -- the require-closure \
         check in oam_engine/build.rs reads them by that shape; update both together"
    );
    let public_fallback = ["events", "buffer", "string_decoder", "async_hooks"];
    for (path, wrap) in js_files.iter() {
        if wrap.is_none() {
            continue;
        }
        let body = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        for quote in ['\'', '"'] {
            let needle = format!("require({quote}");
            let mut rest: &str = &body;
            while let Some(pos) = rest.find(&needle) {
                let after = &rest[pos + needle.len()..];
                let Some(end) = after.find(quote) else { break };
                let id = &after[..end];
                if !(defined.contains(id)
                    || prelude_inline.contains(id)
                    || public_fallback.contains(&id)
                    || flag_gated_absent.contains(&id))
                {
                    panic!(
                        "{path}: require({id:?}) has no vendor define, prelude shim, \
                         or public fallback -- update js_files / loader-prelude"
                    );
                }
                rest = &after[end..];
            }
        }
    }

    let sources: Vec<(String, String)> = js_files
        .iter()
        .map(|(path, wrap)| {
            // cargo compares these files' MTIMES with this script's last run,
            // not their contents: a tree copied in with its mtimes preserved
            // (plain `tar xzf` over a kept target/) can carry changed js whose
            // mtime predates that run, and the old snapshot is reused. A
            // builder that receives source that way must reset the mtimes on
            // extraction (`tar -m`) for this rerun to fire.
            println!("cargo:rerun-if-changed={path}");
            let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
            let text = match wrap {
                Some(id) => format!(
                    "globalThis.__oamVendor.define({id:?}, \
                     function (require, module, exports, process, primordials) {{\n{text}\n}});"
                ),
                None => text,
            };
            (origin_name(path, *wrap), text)
        })
        .collect();

    let platform = v8::new_default_platform(0, false).make_shared();
    v8::V8::initialize_platform(platform);
    v8::V8::initialize();

    let mut isolate = v8::Isolate::snapshot_creator(None, None);
    {
        v8::scope!(let scope, &mut isolate);
        // The DEFAULT context is deliberately left pristine, holding nothing
        // but V8's own intrinsics. Every `Context::New` in a snapshotted
        // isolate deserializes the default context, so anything installed here
        // would surface inside every `vm.createContext` sandbox -- and node's
        // vm contexts carry intrinsics and nothing else. The runtime's own
        // context, with bootstrap.js already evaluated, rides along as an
        // extra context and is deserialized by index at startup.
        let pristine = v8::Context::new(scope, v8::ContextOptions::default());
        scope.set_default_context(pristine);

        let context = v8::Context::new(scope, v8::ContextOptions::default());
        {
            let scope = &mut v8::ContextScope::new(scope, context);
            for (name, text) in &sources {
                let source = v8::String::new(scope, text)
                    .unwrap_or_else(|| panic!("{name}: too long for V8 string"));
                let resource_name = v8::String::new(scope, name)
                    .unwrap_or_else(|| panic!("{name}: not a V8 string"));
                let origin = v8::ScriptOrigin::new(
                    scope,
                    resource_name.into(),
                    0,
                    0,
                    false,
                    0,
                    None,
                    false,
                    false,
                    false,
                    None,
                );
                let script = v8::Script::compile(scope, source, Some(&origin))
                    .unwrap_or_else(|| panic!("{name}: does not compile"));
                script
                    .run(scope)
                    .unwrap_or_else(|| panic!("{name}: failed to evaluate"));
            }
        }
        let index = scope.add_context(context);
        assert_eq!(
            index, RUNTIME_CONTEXT_INDEX,
            "runtime context must land at the index the loader deserializes"
        );
    }
    let blob = isolate
        .create_blob(v8::FunctionCodeHandling::Keep)
        .expect("snapshot serializes");

    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"))
        .join("oam_snapshot.bin");
    std::fs::write(&out, &*blob).expect("snapshot written");
    // Not a `cargo:warning`: that printed "warning: oam_engine@<ver>: oam
    // startup snapshot: N bytes" on every build that reran this script, which
    // read as a defect in a clean build. The size is the size of
    // $OUT_DIR/oam_snapshot.bin, and this line is in the build script's
    // captured stdout (cargo 1.100: target/<profile>/build/oam_engine/<hash>/
    // run/stdout; `-vv` shows it). It is not a staleness signal: the linked
    // V8 changes it too.
    println!("oam startup snapshot: {} bytes", blob.len());
}
