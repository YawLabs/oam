//! End-to-end tests of the fake registry, driven through real sockets by a
//! minimal HTTP/1.1 client written here (no HTTP client dependency: the
//! point is to see exactly what is on the wire).

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use base64::Engine as _;
use oam_test_registry::{
    Behaviors, Fault, Origin, PackageVersion, Registry, RegistryError, RequestKind, Route, Universe,
};
use serde_json::{Value, json};
use sha2::Digest as _;

// ── A raw-socket HTTP client ─────────────────────────────────────────────

const NPM_ACCEPT: &str = "application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8, */*";

#[derive(Debug)]
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("the body is JSON")
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ReplyError {
    /// The connection ended (or failed) before a complete head arrived.
    Closed,
    /// The head promised `expected` body bytes and the connection ended
    /// after `got`.
    Truncated { expected: usize, got: usize },
}

/// One connection. Requests are written by hand and replies are framed by
/// `content-length` alone, so a server that mis-stated a length or failed to
/// keep a connection in sync would desynchronize this client and fail the
/// test.
struct Client {
    stream: TcpStream,
    buffer: Vec<u8>,
}

impl Client {
    fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).expect("connect to the registry");
        // A server bug must fail the test, not hang it.
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        Self {
            stream,
            buffer: Vec::new(),
        }
    }

    fn send_raw(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).expect("write the request");
    }

    fn send(&mut self, method: &str, path: &str, headers: &[(&str, &str)]) {
        let mut request = format!("{method} {path} HTTP/1.1\r\nhost: registry.test\r\n");
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str("\r\n");
        self.send_raw(request.as_bytes());
    }

    fn fill(&mut self) -> bool {
        let mut chunk = [0u8; 8192];
        match self.stream.read(&mut chunk) {
            Ok(0) | Err(_) => false,
            Ok(read) => {
                self.buffer.extend_from_slice(&chunk[..read]);
                true
            }
        }
    }

    fn read_reply(&mut self) -> Result<Reply, ReplyError> {
        let end = loop {
            if let Some(end) = self.buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                break end;
            }
            if !self.fill() {
                return Err(ReplyError::Closed);
            }
        };
        let head = String::from_utf8(self.buffer.drain(..end + 4).collect()).unwrap();
        let mut lines = head.trim_end().split("\r\n");
        let status_line = lines.next().unwrap();
        let status: u16 = status_line
            .strip_prefix("HTTP/1.1 ")
            .unwrap_or_else(|| panic!("not an HTTP/1.1 status line: {status_line:?}"))[..3]
            .parse()
            .unwrap();
        let headers: Vec<(String, String)> = lines
            .map(|line| {
                let (name, value) = line.split_once(": ").expect("a header line");
                (name.to_ascii_lowercase(), value.to_owned())
            })
            .collect();
        let length = headers
            .iter()
            .find(|(name, _)| name == "content-length")
            .map(|(_, value)| value.parse::<usize>().unwrap());
        let expected = match (status, length) {
            (304, None) => 0,
            (304, Some(_)) => panic!("a 304 must not state a content-length"),
            (_, Some(length)) => length,
            (_, None) => panic!("status {status} without a content-length"),
        };
        while self.buffer.len() < expected {
            if !self.fill() {
                return Err(ReplyError::Truncated {
                    expected,
                    got: self.buffer.len(),
                });
            }
        }
        let body = self.buffer.drain(..expected).collect();
        Ok(Reply {
            status,
            headers,
            body,
        })
    }

    fn get(&mut self, path: &str, headers: &[(&str, &str)]) -> Reply {
        self.send("GET", path, headers);
        self.read_reply().expect("a complete reply")
    }

    /// True once the server has closed its side and nothing is buffered.
    fn at_eof(&mut self) -> bool {
        self.buffer.is_empty() && !self.fill()
    }
}

/// One GET on a fresh connection.
fn get(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> Reply {
    Client::connect(addr).get(path, headers)
}

// ── Fixtures ─────────────────────────────────────────────────────────────

/// A small universe that uses every declarable field at least once.
fn universe() -> Universe {
    let mut universe = Universe::new();
    universe
        .publish(
            "left-pad",
            PackageVersion::new("1.2.0")
                .license("WTFPL")
                .file("index.js", "module.exports = 1;\n"),
        )
        .unwrap()
        .publish(
            "left-pad",
            PackageVersion::new("1.3.0")
                .license("WTFPL")
                .file("index.js", "module.exports = 2;\n")
                .file("lib/util.js", "exports.util = true;\n"),
        )
        .unwrap()
        .publish(
            "@acme/cli",
            PackageVersion::new("2.0.0")
                .license("MIT")
                .dependency("left-pad", "^1.2.0")
                .dev_dependency("typescript", "^5.0.0")
                .optional_dependency("fsevents", "~2.3.0")
                .peer_dependency("react", ">=17")
                .peer_dependency("react-dom", ">=17")
                .optional_peer("react-dom")
                .bin("acme", "bin/acme.js")
                .script("postinstall", "node scripts/setup.js")
                .engine("node", ">=18")
                .os(["linux", "darwin", "win32"])
                .cpu(["x64", "arm64"])
                .libc(["glibc"])
                .funding(json!({ "type": "github", "url": "https://example.test/sponsor" }))
                .field("main", json!("./index.js"))
                .deprecated("use @acme/cli-next")
                .published_at("2024-06-01T12:00:00.000Z")
                .executable("bin/acme.js", "#!/usr/bin/env node\nconsole.log('acme');\n")
                .file("index.js", "module.exports = 'acme';\n"),
        )
        .unwrap();
    universe
}

fn sha512_integrity(bytes: &[u8]) -> String {
    format!(
        "sha512-{}",
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(bytes))
    )
}

fn sha1_hex(bytes: &[u8]) -> String {
    sha1::Sha1::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(bytes)
        .read_to_end(&mut out)
        .expect("a gzip stream");
    out
}

/// The entries of a `.tgz` as `(path, mode, mtime, contents)`.
fn untar(tgz: &[u8]) -> Vec<(String, u32, u64, Vec<u8>)> {
    let tar_bytes = gunzip(tgz);
    let mut archive = tar::Archive::new(tar_bytes.as_slice());
    archive
        .entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            assert_eq!(entry.header().entry_type(), tar::EntryType::Regular);
            assert_eq!(entry.header().uid().unwrap(), 0);
            assert_eq!(entry.header().gid().unwrap(), 0);
            let path = entry.path().unwrap().to_str().unwrap().replace('\\', "/");
            let mode = entry.header().mode().unwrap();
            let mtime = entry.header().mtime().unwrap();
            let mut contents = Vec::new();
            entry.read_to_end(&mut contents).unwrap();
            (path, mode, mtime, contents)
        })
        .collect()
}

// ── Packuments ───────────────────────────────────────────────────────────

#[test]
fn full_packument_is_served_without_an_install_v1_accept() {
    let registry = Registry::start(universe()).unwrap();
    for headers in [
        &[][..],
        &[("accept", "application/json")],
        &[("accept", "*/*")],
    ] {
        let reply = get(registry.addr(), "/left-pad", headers);
        assert_eq!(reply.status, 200);
        assert_eq!(reply.header("content-type"), Some("application/json"));
        assert_eq!(reply.header("content-encoding"), None);
        assert_eq!(reply.header("etag"), None);

        let doc = reply.json();
        assert_eq!(doc["_id"], "left-pad");
        assert_eq!(doc["name"], "left-pad");
        assert_eq!(doc["dist-tags"], json!({ "latest": "1.3.0" }));
        assert_eq!(
            doc["time"],
            json!({
                "created": "2020-01-01T00:00:00.000Z",
                "modified": "2020-01-01T01:00:00.000Z",
                "1.2.0": "2020-01-01T00:00:00.000Z",
                "1.3.0": "2020-01-01T01:00:00.000Z",
            })
        );
        // Publish order, not sorted order, and full manifests.
        let versions = doc["versions"].as_object().unwrap();
        assert_eq!(versions.keys().collect::<Vec<_>>(), ["1.2.0", "1.3.0"]);
        assert_eq!(versions["1.3.0"]["license"], "WTFPL");
        assert_eq!(versions["1.3.0"]["_id"], "left-pad@1.3.0");
        assert!(
            doc.get("modified").is_none(),
            "top-level modified is abbreviated-only"
        );
    }
}

#[test]
fn abbreviated_packument_is_served_when_accept_prefers_it() {
    let registry = Registry::start(universe()).unwrap();
    let reply = get(registry.addr(), "/@acme%2fcli", &[("accept", NPM_ACCEPT)]);
    assert_eq!(reply.status, 200);
    assert_eq!(
        reply.header("content-type"),
        Some("application/vnd.npm.install-v1+json")
    );
    assert_eq!(reply.header("vary"), Some("accept, accept-encoding"));

    let doc = reply.json();
    assert_eq!(
        doc.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["name", "dist-tags", "modified", "versions"]
    );
    assert_eq!(doc["modified"], "2024-06-01T12:00:00.000Z");

    let version = &doc["versions"]["2.0.0"];
    let tarball = registry.tarball("@acme/cli", "2.0.0").unwrap();
    assert_eq!(
        *version,
        json!({
            "name": "@acme/cli",
            "version": "2.0.0",
            "bin": { "acme": "bin/acme.js" },
            "dependencies": { "left-pad": "^1.2.0" },
            "devDependencies": { "typescript": "^5.0.0" },
            "optionalDependencies": { "fsevents": "~2.3.0" },
            "peerDependencies": { "react": ">=17", "react-dom": ">=17" },
            "peerDependenciesMeta": { "react-dom": { "optional": true } },
            "engines": { "node": ">=18" },
            "os": ["linux", "darwin", "win32"],
            "cpu": ["x64", "arm64"],
            "libc": ["glibc"],
            "funding": { "type": "github", "url": "https://example.test/sponsor" },
            "deprecated": "use @acme/cli-next",
            "hasInstallScript": true,
            "dist": {
                "integrity": sha512_integrity(&tarball),
                "shasum": sha1_hex(&tarball),
                "tarball": format!("{}/@acme/cli/-/cli-2.0.0.tgz", registry.url()),
                "fileCount": 3,
                "unpackedSize": untar(&tarball).iter().map(|e| e.3.len()).sum::<usize>(),
            },
        })
    );
    // What the abbreviated form drops is still in the full one.
    let full = get(registry.addr(), "/@acme%2fcli", &[]).json();
    let full_version = &full["versions"]["2.0.0"];
    assert_eq!(full_version["license"], "MIT");
    assert_eq!(full_version["main"], "./index.js");
    assert_eq!(
        full_version["scripts"],
        json!({ "postinstall": "node scripts/setup.js" })
    );
    assert_eq!(full_version["dist"], version["dist"]);
    assert_eq!(full["time"]["2.0.0"], "2024-06-01T12:00:00.000Z");
}

#[test]
fn accept_negotiation_follows_the_weights() {
    let registry = Registry::start(universe()).unwrap();
    let content_type = |accept: &str| {
        get(registry.addr(), "/left-pad", &[("accept", accept)])
            .header("content-type")
            .unwrap()
            .to_owned()
    };
    let abbreviated = "application/vnd.npm.install-v1+json";
    assert_eq!(content_type(abbreviated), abbreviated);
    assert_eq!(
        content_type("application/json;q=0.3, application/vnd.npm.install-v1+json;q=0.4"),
        abbreviated
    );
    assert_eq!(
        content_type("application/json, application/vnd.npm.install-v1+json;q=0.4"),
        "application/json"
    );
    assert_eq!(
        content_type("application/vnd.npm.install-v1+json;q=0"),
        "application/json"
    );
}

#[test]
fn scoped_packuments_answer_to_every_spelling_of_the_slash() {
    let registry = Registry::start(universe()).unwrap();
    let expected = get(registry.addr(), "/@acme%2fcli", &[]);
    assert_eq!(expected.status, 200);
    assert_eq!(expected.json()["name"], "@acme/cli");
    for path in [
        "/@acme%2Fcli",
        "/@acme/cli",
        "/%40acme%2fcli",
        "/@acme%2fcli?write=true",
    ] {
        let reply = get(registry.addr(), path, &[]);
        assert_eq!(reply.status, 200, "{path}");
        assert_eq!(reply.body, expected.body, "{path}");
    }
    assert_eq!(registry.packument_fetches("@acme/cli"), 5);
    // The log keeps each spelling as sent.
    assert_eq!(registry.requests()[1].path, "/@acme%2Fcli");
}

#[test]
fn version_documents_resolve_exact_versions_and_dist_tags() {
    let registry = Registry::start(universe()).unwrap();
    let by_version = get(registry.addr(), "/left-pad/1.3.0", &[]);
    assert_eq!(by_version.status, 200);
    assert_eq!(by_version.header("content-type"), Some("application/json"));
    let doc = by_version.json();
    assert_eq!(doc["version"], "1.3.0");
    assert_eq!(doc["license"], "WTFPL");
    assert_eq!(
        doc["dist"]["tarball"],
        registry.tarball_url("left-pad", "1.3.0")
    );

    assert_eq!(
        get(registry.addr(), "/left-pad/latest", &[]).body,
        by_version.body
    );
    assert_eq!(
        get(registry.addr(), "/@acme%2fcli/2.0.0", &[]).json()["name"],
        "@acme/cli"
    );
    assert_eq!(
        get(registry.addr(), "/@acme/cli/latest", &[]).json()["version"],
        "2.0.0"
    );

    let missing = get(registry.addr(), "/left-pad/9.9.9", &[]);
    assert_eq!(missing.status, 404);
    assert_eq!(
        missing.json(),
        json!({ "error": "version not found: 9.9.9" })
    );
    let unknown = get(registry.addr(), "/nope/1.0.0", &[]);
    assert_eq!(unknown.status, 404);
    assert_eq!(unknown.json(), json!({ "error": "Not found" }));
}

// ── Tarballs ─────────────────────────────────────────────────────────────

#[test]
fn tarballs_are_real_tgz_files_matching_their_dist_digests() {
    let registry = Registry::start(universe()).unwrap();
    let packument = get(registry.addr(), "/@acme%2fcli", &[("accept", NPM_ACCEPT)]).json();
    let dist = &packument["versions"]["2.0.0"]["dist"];

    // Follow dist.tarball exactly as a client would.
    let url = dist["tarball"].as_str().unwrap();
    let path = url.strip_prefix(&registry.url()).expect("same origin");
    assert_eq!(path, "/@acme/cli/-/cli-2.0.0.tgz");
    let reply = get(registry.addr(), path, &[]);
    assert_eq!(reply.status, 200);
    assert_eq!(
        reply.header("content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(reply.header("content-encoding"), None);

    assert_eq!(dist["integrity"], sha512_integrity(&reply.body));
    assert_eq!(dist["shasum"], sha1_hex(&reply.body));
    assert_eq!(
        registry.integrity("@acme/cli", "2.0.0").unwrap(),
        sha512_integrity(&reply.body)
    );
    assert_eq!(
        registry.shasum("@acme/cli", "2.0.0").unwrap(),
        sha1_hex(&reply.body)
    );
    assert_eq!(registry.tarball("@acme/cli", "2.0.0").unwrap(), reply.body);

    // package.json first, then the files in path order, under package/.
    let entries = untar(&reply.body);
    let listing: Vec<(&str, u32)> = entries.iter().map(|e| (e.0.as_str(), e.1)).collect();
    assert_eq!(
        listing,
        [
            ("package/package.json", 0o644),
            ("package/bin/acme.js", 0o755),
            ("package/index.js", 0o644),
        ]
    );
    // npm's fixed pack time, 1985-10-26T08:15:00Z, on every entry.
    assert!(entries.iter().all(|e| e.2 == 499_162_500));
    assert_eq!(entries[1].3, b"#!/usr/bin/env node\nconsole.log('acme');\n");

    // package.json holds what was declared and nothing registry-side.
    let manifest_text = String::from_utf8(entries[0].3.clone()).unwrap();
    assert!(manifest_text.ends_with("}\n"));
    let manifest: Value = serde_json::from_str(&manifest_text).unwrap();
    assert_eq!(
        manifest,
        json!({
            "name": "@acme/cli",
            "version": "2.0.0",
            "license": "MIT",
            "bin": { "acme": "bin/acme.js" },
            "scripts": { "postinstall": "node scripts/setup.js" },
            "dependencies": { "left-pad": "^1.2.0" },
            "devDependencies": { "typescript": "^5.0.0" },
            "optionalDependencies": { "fsevents": "~2.3.0" },
            "peerDependencies": { "react": ">=17", "react-dom": ">=17" },
            "peerDependenciesMeta": { "react-dom": { "optional": true } },
            "engines": { "node": ">=18" },
            "os": ["linux", "darwin", "win32"],
            "cpu": ["x64", "arm64"],
            "libc": ["glibc"],
            "funding": { "type": "github", "url": "https://example.test/sponsor" },
            "main": "./index.js",
        })
    );
    for registry_side in ["deprecated", "hasInstallScript", "dist", "_id"] {
        assert!(manifest.get(registry_side).is_none(), "{registry_side}");
    }
}

#[test]
fn tarball_bytes_and_integrity_are_identical_across_independent_servers() {
    let first = Registry::start(universe()).unwrap();
    let second = Registry::start(universe()).unwrap();
    assert_ne!(first.addr(), second.addr());

    for (name, version) in [
        ("left-pad", "1.2.0"),
        ("left-pad", "1.3.0"),
        ("@acme/cli", "2.0.0"),
    ] {
        let path = first
            .tarball_url(name, version)
            .strip_prefix(&first.url())
            .unwrap()
            .to_owned();
        let a = get(first.addr(), &path, &[]);
        let b = get(second.addr(), &path, &[]);
        assert_eq!(a.status, 200);
        assert_eq!(a.body, b.body, "{name}@{version}");
        assert_eq!(
            first.integrity(name, version),
            second.integrity(name, version)
        );
        assert_eq!(first.shasum(name, version), second.shasum(name, version));
        assert_eq!(
            first.integrity(name, version).unwrap(),
            sha512_integrity(&a.body)
        );
    }
    // Distinct contents do get distinct digests.
    assert_ne!(
        first.integrity("left-pad", "1.2.0"),
        first.integrity("left-pad", "1.3.0")
    );
}

/// The digests of one fixed declaration, pinned. This is the cross-platform
/// and cross-release half of determinism: the value was computed once and
/// must come out the same on every host and after every dependency upgrade,
/// or integrity strings checked into fixtures elsewhere go stale. When the
/// values were recorded the archive was also listed and extracted with GNU
/// tar and bsdtar, and hashed with sha1sum and openssl, which agreed.
#[test]
fn pinned_digests_of_a_fixed_declaration() {
    let mut universe = Universe::new();
    universe
        .publish(
            "pinned",
            PackageVersion::new("1.0.0")
                .license("MIT")
                .dependency("left-pad", "^1.3.0")
                .bin("pinned", "cli.js")
                .executable("cli.js", "#!/usr/bin/env node\n")
                .file("lib/index.js", "module.exports = 42;\n"),
        )
        .unwrap();
    assert_eq!(
        universe.integrity("pinned", "1.0.0").unwrap(),
        "sha512-5PRf6OKCdvwk6x/m2AsW43WEnTP56vG8qHmYWgEZTim48QbExHjTY9GfYYs8gdZPSU6MbWDQqe0eNb54g6lotw=="
    );
    assert_eq!(
        universe.shasum("pinned", "1.0.0").unwrap(),
        "b1641c606f26af9e806451e5538497089a7d59fe"
    );
    assert_eq!(universe.tarball("pinned", "1.0.0").unwrap().len(), 4119);
}

#[test]
fn integrity_depends_on_contents_only() {
    let build = |version: PackageVersion| {
        let mut universe = Universe::new();
        universe.publish("pkg", version).unwrap();
        universe.integrity("pkg", "1.0.0").unwrap().to_owned()
    };
    let base = || {
        PackageVersion::new("1.0.0")
            .file("a.js", "a")
            .file("b.js", "b")
    };
    let reference = build(base());

    // Registry-side metadata and declaration order of files do not matter.
    assert_eq!(
        build(base().published_at("2031-01-02T03:04:05.678Z")),
        reference
    );
    assert_eq!(build(base().deprecated("old").tag("next")), reference);
    assert_eq!(build(base().has_install_script(true)), reference);
    assert_eq!(
        build(
            PackageVersion::new("1.0.0")
                .file("b.js", "b")
                .file("a.js", "a")
        ),
        reference
    );
    // Contents, modes and manifest fields do.
    assert_ne!(build(base().file("a.js", "A")), reference);
    assert_ne!(build(base().executable("a.js", "a")), reference);
    assert_ne!(build(base().license("MIT")), reference);
}

#[test]
fn long_file_paths_survive_the_ustar_split() {
    let long = format!("{}/{}/file.js", "d".repeat(90), "e".repeat(40));
    let mut universe = Universe::new();
    universe
        .publish(
            "deep",
            PackageVersion::new("1.0.0").file(long.clone(), "deep\n"),
        )
        .unwrap();
    let entries = untar(universe.tarball("deep", "1.0.0").unwrap());
    assert_eq!(entries[1].0, format!("package/{long}"));
    assert_eq!(entries[1].3, b"deep\n");
}

// ── 404 and 405 ──────────────────────────────────────────────────────────

#[test]
fn unknown_packages_versions_and_paths_get_registry_style_404s() {
    let registry = Registry::start(universe()).unwrap();
    let not_found = json!({ "error": "Not found" });
    for path in [
        "/nope",
        "/@acme%2fnope",
        "/@nope%2fcli",
        "/nope/-/nope-1.0.0.tgz",
        "/",
        "/@acme",
        "/left-pad/-/other-1.0.0.tgz",
        "/a/b/c/d",
        "/%zz",
    ] {
        let reply = get(registry.addr(), path, &[("accept", NPM_ACCEPT)]);
        assert_eq!(reply.status, 404, "{path}");
        assert_eq!(
            reply.header("content-type"),
            Some("application/json"),
            "{path}"
        );
        assert_eq!(reply.json(), not_found, "{path}");
    }
    let reply = get(registry.addr(), "/left-pad/-/left-pad-9.9.9.tgz", &[]);
    assert_eq!(reply.status, 404);
    assert_eq!(reply.json(), json!({ "error": "version not found: 9.9.9" }));

    // Requests for missing packages are still routed and logged as such.
    assert_eq!(registry.packument_fetches("nope"), 1);
    assert_eq!(registry.tarball_fetches("left-pad", "9.9.9"), 1);
    assert_eq!(registry.requests()[4].kind, RequestKind::Other);
}

#[test]
fn methods_other_than_get_are_refused_by_name() {
    let registry = Registry::start(universe()).unwrap();
    let mut client = Client::connect(registry.addr());
    for method in ["HEAD", "PUT", "DELETE", "POST"] {
        client.send(method, "/left-pad", &[("content-length", "0")]);
        let reply = client.read_reply().unwrap();
        assert_eq!(reply.status, 405, "{method}");
        assert_eq!(reply.header("allow"), Some("GET"));
        assert_eq!(reply.json(), json!({ "error": "method not allowed" }));
    }
    assert_eq!(registry.requests()[1].method, "PUT");
    assert_eq!(registry.requests()[1].status, 405);
}

// ── gzip ─────────────────────────────────────────────────────────────────

#[test]
fn packuments_are_gzipped_only_when_enabled_and_offered() {
    let registry =
        Registry::start_with(universe(), Behaviors::new().gzip(Route::Packuments)).unwrap();
    let identity = get(registry.addr(), "/left-pad", &[("accept", NPM_ACCEPT)]);
    assert_eq!(identity.header("content-encoding"), None);

    for offer in ["gzip", "gzip, deflate, br", "br;q=1.0, gzip;q=0.5", "*"] {
        let reply = get(
            registry.addr(),
            "/left-pad",
            &[("accept", NPM_ACCEPT), ("accept-encoding", offer)],
        );
        assert_eq!(reply.status, 200);
        assert_eq!(reply.header("content-encoding"), Some("gzip"), "{offer}");
        assert_eq!(
            reply.header("content-type"),
            Some("application/vnd.npm.install-v1+json")
        );
        assert_ne!(reply.body, identity.body);
        assert_eq!(gunzip(&reply.body), identity.body, "{offer}");
    }
    for no_offer in ["identity", "br, deflate", "gzip;q=0"] {
        let reply = get(
            registry.addr(),
            "/left-pad",
            &[("accept", NPM_ACCEPT), ("accept-encoding", no_offer)],
        );
        assert_eq!(reply.header("content-encoding"), None, "{no_offer}");
        assert_eq!(reply.body, identity.body, "{no_offer}");
    }
}

#[test]
fn gzip_is_off_by_default_and_can_be_scoped_to_one_package() {
    let offer = [("accept-encoding", "gzip")];
    let plain = Registry::start(universe()).unwrap();
    assert_eq!(
        get(plain.addr(), "/left-pad", &offer).header("content-encoding"),
        None
    );

    let scoped = Registry::start_with(
        universe(),
        Behaviors::new().gzip(Route::packument("left-pad")),
    )
    .unwrap();
    assert_eq!(
        get(scoped.addr(), "/left-pad", &offer).header("content-encoding"),
        Some("gzip")
    );
    assert_eq!(
        get(scoped.addr(), "/@acme%2fcli", &offer).header("content-encoding"),
        None
    );
}

#[test]
fn tarballs_are_never_content_encoded() {
    // Even with gzip on for every route and a client that offers it.
    let registry = Registry::start_with(universe(), Behaviors::new().gzip(Route::All)).unwrap();
    let reply = get(
        registry.addr(),
        "/left-pad/-/left-pad-1.3.0.tgz",
        &[("accept-encoding", "gzip")],
    );
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("content-encoding"), None);
    assert_eq!(reply.body, registry.tarball("left-pad", "1.3.0").unwrap());
    assert_eq!(
        sha512_integrity(&reply.body),
        registry.integrity("left-pad", "1.3.0").unwrap()
    );
    // Route::All does cover the other JSON document.
    let manifest = get(
        registry.addr(),
        "/left-pad/1.3.0",
        &[("accept-encoding", "gzip")],
    );
    assert_eq!(manifest.header("content-encoding"), Some("gzip"));
}

// ── ETag and 304 ─────────────────────────────────────────────────────────

#[test]
fn etags_revalidate_packuments_until_the_document_changes() {
    let registry = Registry::start_with(universe(), Behaviors::new().etag(Route::All)).unwrap();
    let abbreviated = [("accept", NPM_ACCEPT)];
    let first = get(registry.addr(), "/left-pad", &abbreviated);
    let etag = first.header("etag").expect("an etag").to_owned();
    assert!(etag.starts_with("W/\"") && etag.ends_with('"'), "{etag}");
    // Stable while nothing changes; different for the other representation.
    assert_eq!(
        get(registry.addr(), "/left-pad", &abbreviated).header("etag"),
        Some(&*etag)
    );
    assert_ne!(
        get(registry.addr(), "/left-pad", &[]).header("etag"),
        Some(&*etag)
    );

    // 304 with no body, and the connection stays usable afterwards.
    let mut client = Client::connect(registry.addr());
    let revalidated = client.get(
        "/left-pad",
        &[("accept", NPM_ACCEPT), ("if-none-match", &etag)],
    );
    assert_eq!(revalidated.status, 304);
    assert!(revalidated.body.is_empty());
    assert_eq!(revalidated.header("etag"), Some(&*etag));
    assert_eq!(revalidated.header("vary"), Some("accept, accept-encoding"));
    assert_eq!(revalidated.header("content-length"), None);
    assert_eq!(client.get("/left-pad", &abbreviated).body, first.body);

    // Lists, strong spellings and * match too; a stale tag does not.
    for matching in [
        format!("\"x\", {etag}"),
        etag.replace("W/", ""),
        "*".to_owned(),
    ] {
        let reply = client.get(
            "/left-pad",
            &[("accept", NPM_ACCEPT), ("if-none-match", &matching)],
        );
        assert_eq!(reply.status, 304, "{matching}");
    }
    let stale = client.get(
        "/left-pad",
        &[("accept", NPM_ACCEPT), ("if-none-match", "W/\"0000\"")],
    );
    assert_eq!(stale.status, 200);

    // A publish changes the document, so the old validator stops matching.
    registry
        .publish("left-pad", PackageVersion::new("1.4.0"))
        .unwrap();
    let after_publish = client.get(
        "/left-pad",
        &[("accept", NPM_ACCEPT), ("if-none-match", &etag)],
    );
    assert_eq!(after_publish.status, 200);
    let new_etag = after_publish.header("etag").unwrap().to_owned();
    assert_ne!(new_etag, etag);
    assert_eq!(after_publish.json()["dist-tags"]["latest"], "1.4.0");

    // And so does moving a dist-tag.
    registry
        .set_dist_tag("left-pad", "latest", "1.3.0")
        .unwrap();
    let after_tag = client.get(
        "/left-pad",
        &[("accept", NPM_ACCEPT), ("if-none-match", &new_etag)],
    );
    assert_eq!(after_tag.status, 200);
    assert_eq!(after_tag.json()["dist-tags"]["latest"], "1.3.0");

    let statuses: Vec<u16> = registry
        .requests_matching(&Route::packument("left-pad"))
        .iter()
        .map(|request| request.status)
        .collect();
    assert_eq!(
        statuses,
        [200, 200, 200, 304, 200, 304, 304, 304, 200, 200, 200]
    );
}

#[test]
fn etags_work_for_tarballs_and_together_with_gzip() {
    let registry = Registry::start_with(
        universe(),
        Behaviors::new().etag(Route::All).gzip(Route::Packuments),
    )
    .unwrap();
    let path = "/left-pad/-/left-pad-1.3.0.tgz";
    let tarball = get(registry.addr(), path, &[]);
    let etag = format!("\"{}\"", registry.shasum("left-pad", "1.3.0").unwrap());
    assert_eq!(tarball.header("etag"), Some(&*etag));
    let revalidated = get(registry.addr(), path, &[("if-none-match", &etag)]);
    assert_eq!(revalidated.status, 304);
    assert!(revalidated.body.is_empty());

    let gzipped = get(registry.addr(), "/left-pad", &[("accept-encoding", "gzip")]);
    assert_eq!(gzipped.header("content-encoding"), Some("gzip"));
    let packument_etag = gzipped.header("etag").unwrap().to_owned();
    let revalidated = get(
        registry.addr(),
        "/left-pad",
        &[
            ("accept-encoding", "gzip"),
            ("if-none-match", &packument_etag),
        ],
    );
    assert_eq!(revalidated.status, 304);
}

#[test]
fn without_the_etag_behaviour_if_none_match_is_ignored() {
    let registry = Registry::start_with(
        universe(),
        Behaviors::new().etag(Route::packument("left-pad")),
    )
    .unwrap();
    // On for left-pad's packument only.
    assert!(
        get(registry.addr(), "/left-pad", &[])
            .header("etag")
            .is_some()
    );
    for path in ["/@acme%2fcli", "/left-pad/-/left-pad-1.3.0.tgz"] {
        let reply = get(registry.addr(), path, &[("if-none-match", "*")]);
        assert_eq!(reply.status, 200, "{path}");
        assert_eq!(reply.header("etag"), None, "{path}");
    }
    // Errors never carry a validator.
    assert_eq!(
        get(registry.addr(), "/left-pad/9.9.9", &[]).header("etag"),
        None
    );
}

// ── Authentication ───────────────────────────────────────────────────────

#[test]
fn a_private_scope_requires_its_token_and_leaves_the_rest_public() {
    let registry = Registry::start_with(
        universe(),
        Behaviors::new().require_token(Route::scope("@acme"), "s3cret"),
    )
    .unwrap();
    for path in [
        "/@acme%2fcli",
        "/@acme/cli/2.0.0",
        "/@acme/cli/-/cli-2.0.0.tgz",
    ] {
        let anonymous = get(registry.addr(), path, &[]);
        assert_eq!(anonymous.status, 401, "{path}");
        assert_eq!(anonymous.header("www-authenticate"), Some("Bearer"));
        assert_eq!(
            anonymous.json(),
            json!({ "error": "authentication required" })
        );

        for wrong in ["Bearer nope", "Basic czNjcmV0", "s3cret"] {
            let reply = get(registry.addr(), path, &[("authorization", wrong)]);
            assert_eq!(reply.status, 403, "{path} with {wrong}");
            assert_eq!(reply.json(), json!({ "error": "forbidden" }));
        }
        for right in ["Bearer s3cret", "bearer s3cret"] {
            let reply = get(registry.addr(), path, &[("authorization", right)]);
            assert_eq!(reply.status, 200, "{path} with {right}");
        }
    }
    // Unscoped packages, and unroutable paths, need nothing.
    assert_eq!(get(registry.addr(), "/left-pad", &[]).status, 200);
    assert_eq!(
        get(registry.addr(), "/left-pad/-/left-pad-1.3.0.tgz", &[]).status,
        200
    );
    assert_eq!(get(registry.addr(), "/", &[]).status, 404);
}

#[test]
fn a_private_registry_requires_its_token_everywhere() {
    let registry = Registry::start_with(
        universe(),
        Behaviors::new().require_token(Route::All, "tok"),
    )
    .unwrap();
    for path in [
        "/left-pad",
        "/@acme%2fcli",
        "/left-pad/-/left-pad-1.3.0.tgz",
        "/nope",
        "/",
    ] {
        assert_eq!(get(registry.addr(), path, &[]).status, 401, "{path}");
        assert_eq!(
            get(registry.addr(), path, &[("authorization", "Bearer other")]).status,
            403,
            "{path}"
        );
    }
    let authorized = [("authorization", "Bearer tok")];
    assert_eq!(get(registry.addr(), "/left-pad", &authorized).status, 200);
    assert_eq!(get(registry.addr(), "/nope", &authorized).status, 404);

    // The log shows whether, and which, credentials were presented.
    let log = registry.requests();
    assert!(!log[0].has_authorization());
    assert_eq!(log[0].bearer_token(), None);
    assert_eq!(log[1].authorization().as_deref(), Some("Bearer other"));
    assert_eq!(log[1].bearer_token().as_deref(), Some("other"));
    assert_eq!((log[0].status, log[1].status), (401, 403));
}

#[test]
fn overlapping_token_rules_must_all_be_satisfied() {
    let registry = Registry::start_with(
        universe(),
        Behaviors::new()
            .require_token(Route::All, "shared")
            .require_token(Route::scope("@acme"), "shared"),
    )
    .unwrap();
    let authorized = [("authorization", "Bearer shared")];
    assert_eq!(
        get(registry.addr(), "/@acme%2fcli", &authorized).status,
        200
    );

    let conflicting = Registry::start_with(
        universe(),
        Behaviors::new()
            .require_token(Route::All, "one")
            .require_token(Route::scope("@acme"), "two"),
    )
    .unwrap();
    for token in ["Bearer one", "Bearer two"] {
        let reply = get(
            conflicting.addr(),
            "/@acme%2fcli",
            &[("authorization", token)],
        );
        assert_eq!(reply.status, 403, "{token}");
    }
    assert_eq!(
        get(
            conflicting.addr(),
            "/left-pad",
            &[("authorization", "Bearer one")]
        )
        .status,
        200
    );
}

// ── Injected failures ────────────────────────────────────────────────────

#[test]
fn server_errors_last_for_the_chosen_number_of_requests() {
    let registry = Registry::start_with(
        universe(),
        Behaviors::new().inject(Route::packument("left-pad"), Fault::ServerError, 2),
    )
    .unwrap();
    let mut client = Client::connect(registry.addr());
    // Another route is untouched while the fault is pending.
    assert_eq!(client.get("/@acme%2fcli", &[]).status, 200);
    for _ in 0..2 {
        let reply = client.get("/left-pad", &[]);
        assert_eq!(reply.status, 500);
        assert_eq!(reply.json(), json!({ "error": "internal server error" }));
    }
    assert_eq!(client.get("/left-pad", &[]).status, 200);

    let log = registry.requests();
    assert_eq!(
        log.iter().map(|r| r.fault).collect::<Vec<_>>(),
        [
            None,
            Some(Fault::ServerError),
            Some(Fault::ServerError),
            None
        ]
    );
    assert_eq!(registry.packument_fetches("left-pad"), 3);
}

#[test]
fn rate_limits_carry_retry_after_and_can_be_injected_while_running() {
    let registry = Registry::start(universe()).unwrap();
    assert_eq!(get(registry.addr(), "/left-pad", &[]).status, 200);

    registry.inject(
        Route::Tarballs,
        Fault::RateLimited {
            retry_after_secs: 7,
        },
        1,
    );
    // A packument is not a tarball: the fault waits for its route.
    assert_eq!(get(registry.addr(), "/left-pad", &[]).status, 200);
    let limited = get(registry.addr(), "/left-pad/-/left-pad-1.3.0.tgz", &[]);
    assert_eq!(limited.status, 429);
    assert_eq!(limited.header("retry-after"), Some("7"));
    assert_eq!(limited.json(), json!({ "error": "rate limited" }));
    assert_eq!(
        get(registry.addr(), "/left-pad/-/left-pad-1.3.0.tgz", &[]).status,
        200
    );

    // Pending faults can be withdrawn.
    registry.inject(Route::All, Fault::ServerError, 100);
    assert_eq!(get(registry.addr(), "/left-pad", &[]).status, 500);
    registry.clear_faults();
    assert_eq!(get(registry.addr(), "/left-pad", &[]).status, 200);
}

#[test]
fn a_dropped_connection_delivers_a_full_length_head_and_half_a_body() {
    let registry = Registry::start(universe()).unwrap();
    let path = "/left-pad/-/left-pad-1.3.0.tgz";
    let full = registry.tarball("left-pad", "1.3.0").unwrap().len();
    registry.inject(Route::tarball("left-pad", "1.3.0"), Fault::DropMidBody, 1);

    let mut client = Client::connect(registry.addr());
    client.send("GET", path, &[]);
    match client.read_reply() {
        Err(ReplyError::Truncated { expected, got }) => {
            assert_eq!(expected, full, "the head states the real length");
            assert!(got < expected, "got {got} of {expected}");
        }
        other => panic!("expected a truncated body, got {other:?}"),
    }

    // The log names the status that was cut short, and the retry succeeds.
    let logged = &registry.requests()[0];
    assert_eq!(
        (logged.status, logged.fault),
        (200, Some(Fault::DropMidBody))
    );
    let retry = get(registry.addr(), path, &[]);
    assert_eq!(retry.status, 200);
    assert_eq!(retry.body.len(), full);
}

#[test]
fn a_dropped_bodiless_response_sends_nothing() {
    let registry = Registry::start_with(
        universe(),
        Behaviors::new().redirect_tarballs(Route::Tarballs).inject(
            Route::Tarballs,
            Fault::DropMidBody,
            1,
        ),
    )
    .unwrap();
    let mut client = Client::connect(registry.addr());
    client.send("GET", "/left-pad/-/left-pad-1.3.0.tgz", &[]);
    assert_eq!(client.read_reply().unwrap_err(), ReplyError::Closed);
}

#[test]
fn a_slow_response_is_delayed_then_complete() {
    let registry = Registry::start(universe()).unwrap();
    let delay = Duration::from_millis(300);
    registry.inject(Route::packument("left-pad"), Fault::Slow(delay), 1);

    let started = Instant::now();
    let slow = get(registry.addr(), "/left-pad", &[]);
    let elapsed = started.elapsed();
    assert_eq!(slow.status, 200);
    assert_eq!(slow.json()["name"], "left-pad");
    assert!(elapsed >= delay, "answered after only {elapsed:?}");
    assert_eq!(registry.requests()[0].fault, Some(Fault::Slow(delay)));

    // Only that one request was slow. (No upper bound is asserted on the
    // slow one: a loaded host may add any amount.)
    let started = Instant::now();
    assert_eq!(get(registry.addr(), "/left-pad", &[]).status, 200);
    assert!(started.elapsed() < delay + Duration::from_secs(10));
    assert_eq!(registry.requests()[1].fault, None);
}

// ── Redirects to a second origin ─────────────────────────────────────────

#[test]
fn tarball_redirects_cross_to_an_origin_that_takes_no_credentials() {
    let registry = Registry::start_with(
        universe(),
        Behaviors::new()
            .require_token(Route::All, "tok")
            .redirect_tarballs(Route::Tarballs),
    )
    .unwrap();
    assert_ne!(registry.addr(), registry.tarball_host_addr());
    assert_ne!(registry.url(), registry.tarball_host_url());
    let path = "/@acme/cli/-/cli-2.0.0.tgz";
    let authorized = [("authorization", "Bearer tok")];

    // Credentials are still checked before the redirect is revealed.
    assert_eq!(get(registry.addr(), path, &[]).status, 401);
    let redirect = get(registry.addr(), path, &authorized);
    assert_eq!(redirect.status, 302);
    assert!(redirect.body.is_empty());
    let location = redirect.header("location").unwrap();
    assert_eq!(location, format!("{}{path}", registry.tarball_host_url()));

    // A well-behaved client follows it WITHOUT the registry's token.
    let followed = get(registry.tarball_host_addr(), path, &[]);
    assert_eq!(followed.status, 200);
    assert_eq!(
        followed.body,
        registry.tarball("@acme/cli", "2.0.0").unwrap()
    );

    // Packuments are never redirected and still advertise the registry URL.
    let packument = get(registry.addr(), "/@acme%2fcli", &authorized);
    assert_eq!(packument.status, 200);
    assert_eq!(
        packument.json()["versions"]["2.0.0"]["dist"]["tarball"],
        format!("{}{path}", registry.url())
    );
    // A tarball that does not exist is a 404, not a redirect to one.
    assert_eq!(
        get(registry.addr(), "/@acme/cli/-/cli-9.9.9.tgz", &authorized).status,
        404
    );

    // The log tells the two origins apart: this is the credential-scoping
    // assertion a client test makes.
    let tarball_requests = registry.requests_matching(&Route::tarball("@acme/cli", "2.0.0"));
    let seen: Vec<(Origin, u16, bool)> = tarball_requests
        .iter()
        .map(|r| (r.origin, r.status, r.has_authorization()))
        .collect();
    assert_eq!(
        seen,
        [
            (Origin::Registry, 401, false),
            (Origin::Registry, 302, true),
            (Origin::TarballHost, 200, false),
        ]
    );
    assert_eq!(registry.tarball_fetches("@acme/cli", "2.0.0"), 3);
}

#[test]
fn the_tarball_host_serves_tarballs_and_nothing_else() {
    let registry = Registry::start_with(
        universe(),
        Behaviors::new().redirect_tarballs(Route::package("left-pad")),
    )
    .unwrap();
    let host = registry.tarball_host_addr();
    assert_eq!(get(host, "/left-pad/-/left-pad-1.3.0.tgz", &[]).status, 200);
    for path in ["/left-pad", "/left-pad/1.3.0", "/@acme%2fcli", "/"] {
        let reply = get(host, path, &[]);
        assert_eq!(reply.status, 404, "{path}");
        assert_eq!(reply.json(), json!({ "error": "Not found" }));
    }
    assert_eq!(
        get(host, "/left-pad/-/left-pad-9.9.9.tgz", &[]).json(),
        json!({ "error": "version not found: 9.9.9" })
    );

    // The redirect was scoped to one package; the other is served in place.
    assert_eq!(
        get(registry.addr(), "/left-pad/-/left-pad-1.3.0.tgz", &[]).status,
        302
    );
    assert_eq!(
        get(registry.addr(), "/@acme/cli/-/cli-2.0.0.tgz", &[]).status,
        200
    );
}

// ── The request log ──────────────────────────────────────────────────────

#[test]
fn the_log_records_requests_in_arrival_order_with_their_headers() {
    let registry = Registry::start(universe()).unwrap();
    assert!(registry.requests().is_empty());

    let mut client = Client::connect(registry.addr());
    client.get(
        "/@acme%2fcli",
        &[
            ("Accept", NPM_ACCEPT),
            ("Accept-Encoding", "gzip, br"),
            ("Authorization", "Bearer abc123"),
            ("If-None-Match", "W/\"old\""),
            ("User-Agent", "oam/0.0.0 test"),
            ("X-Custom", "one"),
            ("X-Custom", "two"),
        ],
    );
    client.get("/left-pad/-/left-pad-1.3.0.tgz", &[]);
    client.get("/left-pad", &[]);
    client.get("/left-pad", &[]);

    let log = registry.requests();
    assert_eq!(log.len(), 4);
    let first = &log[0];
    assert_eq!(first.origin, Origin::Registry);
    assert_eq!(first.method, "GET");
    assert_eq!(first.path, "/@acme%2fcli");
    assert_eq!(
        first.kind,
        RequestKind::Packument {
            name: "@acme/cli".to_owned()
        }
    );
    assert_eq!(first.status, 200);
    assert_eq!(first.fault, None);
    assert_eq!(first.accept().as_deref(), Some(NPM_ACCEPT));
    assert_eq!(first.accept_encoding().as_deref(), Some("gzip, br"));
    assert_eq!(first.authorization().as_deref(), Some("Bearer abc123"));
    assert!(first.has_authorization());
    assert_eq!(first.bearer_token().as_deref(), Some("abc123"));
    assert_eq!(first.if_none_match().as_deref(), Some("W/\"old\""));
    assert_eq!(first.user_agent().as_deref(), Some("oam/0.0.0 test"));
    assert_eq!(first.header("host").as_deref(), Some("registry.test"));
    assert_eq!(first.header("x-custom").as_deref(), Some("one, two"));

    // Headers that were not sent read as absent, not as empty.
    let second = &log[1];
    assert_eq!(
        second.kind,
        RequestKind::Tarball {
            name: "left-pad".to_owned(),
            version: "1.3.0".to_owned()
        }
    );
    assert_eq!(second.accept(), None);
    assert_eq!(second.accept_encoding(), None);
    assert_eq!(second.authorization(), None);
    assert!(!second.has_authorization());
    assert_eq!(second.if_none_match(), None);
    assert_eq!(second.user_agent(), None);

    assert_eq!(
        log.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
        [
            "/@acme%2fcli",
            "/left-pad/-/left-pad-1.3.0.tgz",
            "/left-pad",
            "/left-pad"
        ]
    );
    assert_eq!(registry.packument_fetches("left-pad"), 2);
    assert_eq!(registry.packument_fetches("@acme/cli"), 1);
    assert_eq!(registry.packument_fetches("never-asked"), 0);
    assert_eq!(registry.tarball_fetches("left-pad", "1.3.0"), 1);
    assert_eq!(registry.tarball_fetches("left-pad", "1.2.0"), 0);
    assert_eq!(
        registry
            .requests_matching(&Route::package("left-pad"))
            .len(),
        3
    );
    assert_eq!(registry.requests_matching(&Route::Packuments).len(), 3);
    assert_eq!(registry.requests_matching(&Route::scope("@acme")).len(), 1);

    registry.clear_requests();
    assert!(registry.requests().is_empty());
    assert_eq!(registry.packument_fetches("left-pad"), 0);
    client.get("/left-pad", &[]);
    assert_eq!(registry.packument_fetches("left-pad"), 1);
}

#[test]
fn the_log_is_consistent_under_concurrent_clients() {
    let registry = Registry::start(universe()).unwrap();
    let addr = registry.addr();
    let clients: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(move || {
                let mut client = Client::connect(addr);
                for _ in 0..25 {
                    assert_eq!(client.get("/left-pad", &[]).status, 200);
                    assert_eq!(
                        client.get("/left-pad/-/left-pad-1.3.0.tgz", &[]).status,
                        200
                    );
                }
            })
        })
        .collect();
    for client in clients {
        client.join().unwrap();
    }
    assert_eq!(registry.requests().len(), 400);
    assert_eq!(registry.packument_fetches("left-pad"), 200);
    assert_eq!(registry.tarball_fetches("left-pad", "1.3.0"), 200);
}

// ── Mutation while running ───────────────────────────────────────────────

#[test]
fn versions_published_after_start_are_served_and_move_latest() {
    let registry = Registry::start(universe()).unwrap();
    let mut client = Client::connect(registry.addr());
    let before = client.get("/left-pad", &[("accept", NPM_ACCEPT)]).json();
    assert_eq!(before["dist-tags"], json!({ "latest": "1.3.0" }));
    assert!(before["versions"].get("1.4.0").is_none());
    assert_eq!(
        client.get("/left-pad/-/left-pad-1.4.0.tgz", &[]).status,
        404
    );
    assert_eq!(registry.integrity("left-pad", "1.4.0"), None);

    registry
        .publish(
            "left-pad",
            PackageVersion::new("1.4.0").file("index.js", "module.exports = 3;\n"),
        )
        .unwrap();
    // A prerelease published under its own tag leaves latest alone.
    registry
        .publish("left-pad", PackageVersion::new("2.0.0-beta.1").tag("beta"))
        .unwrap();
    // A package that did not exist at start.
    registry
        .publish("brand-new", PackageVersion::new("0.1.0"))
        .unwrap();

    // The same connection sees the new state on its next request.
    let after = client.get("/left-pad", &[("accept", NPM_ACCEPT)]).json();
    assert_eq!(
        after["dist-tags"],
        json!({ "beta": "2.0.0-beta.1", "latest": "1.4.0" })
    );
    assert_eq!(
        after["versions"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["1.2.0", "1.3.0", "1.4.0", "2.0.0-beta.1"]
    );
    assert_ne!(after["modified"], before["modified"]);
    let tarball = client.get("/left-pad/-/left-pad-1.4.0.tgz", &[]);
    assert_eq!(tarball.status, 200);
    assert_eq!(
        after["versions"]["1.4.0"]["dist"]["integrity"],
        sha512_integrity(&tarball.body)
    );
    assert_eq!(untar(&tarball.body)[1].3, b"module.exports = 3;\n");
    assert_eq!(
        client.get("/brand-new", &[]).json()["dist-tags"]["latest"],
        "0.1.0"
    );
    // Earlier versions are untouched by later publishes.
    assert_eq!(
        after["versions"]["1.3.0"]["dist"],
        before["versions"]["1.3.0"]["dist"]
    );

    // Publishing an existing version is refused, on a live server too.
    let duplicate = registry.publish("left-pad", PackageVersion::new("1.4.0"));
    assert!(matches!(
        duplicate,
        Err(RegistryError::DuplicateVersion { .. })
    ));
}

#[test]
fn dist_tags_move_and_other_mutations_apply_while_running() {
    let registry = Registry::start(universe()).unwrap();
    let tags = || get(registry.addr(), "/left-pad", &[]).json()["dist-tags"].clone();
    assert_eq!(tags(), json!({ "latest": "1.3.0" }));

    registry
        .set_dist_tag("left-pad", "latest", "1.2.0")
        .unwrap();
    registry
        .set_dist_tag("left-pad", "stable", "1.3.0")
        .unwrap();
    assert_eq!(tags(), json!({ "latest": "1.2.0", "stable": "1.3.0" }));
    assert_eq!(
        get(registry.addr(), "/left-pad/latest", &[]).json()["version"],
        "1.2.0"
    );

    // A tag cannot point at a version that was never published.
    assert!(matches!(
        registry.set_dist_tag("left-pad", "latest", "9.9.9"),
        Err(RegistryError::UnknownVersion { .. })
    ));
    assert!(matches!(
        registry.set_dist_tag("nope", "latest", "1.0.0"),
        Err(RegistryError::UnknownPackage { .. })
    ));
    assert_eq!(tags(), json!({ "latest": "1.2.0", "stable": "1.3.0" }));

    // `update` runs anything else against the live universe, atomically.
    let integrity_before = registry.integrity("left-pad", "1.3.0");
    registry.update(|universe| {
        universe.remove_dist_tag("left-pad", "stable").unwrap();
        universe
            .deprecate("left-pad", "1.3.0", Some("use 1.4"))
            .unwrap();
    });
    let doc = get(registry.addr(), "/left-pad", &[("accept", NPM_ACCEPT)]).json();
    assert_eq!(doc["dist-tags"], json!({ "latest": "1.2.0" }));
    assert_eq!(doc["versions"]["1.3.0"]["deprecated"], "use 1.4");
    assert!(doc["versions"]["1.2.0"].get("deprecated").is_none());
    assert_eq!(registry.integrity("left-pad", "1.3.0"), integrity_before);

    registry.update(|universe| {
        universe.deprecate("left-pad", "1.3.0", None).unwrap();
    });
    let doc = get(registry.addr(), "/left-pad", &[("accept", NPM_ACCEPT)]).json();
    assert!(doc["versions"]["1.3.0"].get("deprecated").is_none());
}

// ── HTTP/1.1 connection handling ─────────────────────────────────────────

#[test]
fn one_connection_serves_many_requests_including_pipelined_ones() {
    let registry = Registry::start(universe()).unwrap();
    let mut client = Client::connect(registry.addr());
    for _ in 0..5 {
        assert_eq!(client.get("/left-pad", &[]).status, 200);
        assert_eq!(client.get("/nope", &[]).status, 404);
        assert_eq!(
            client.get("/left-pad/-/left-pad-1.3.0.tgz", &[]).status,
            200
        );
    }

    // Three requests in one write; three replies, in order.
    client.send_raw(
        b"GET /left-pad HTTP/1.1\r\nhost: x\r\n\r\n\
          GET /nope HTTP/1.1\r\nhost: x\r\n\r\n\
          GET /@acme%2fcli HTTP/1.1\r\nhost: x\r\n\r\n",
    );
    let replies: Vec<Reply> = (0..3).map(|_| client.read_reply().unwrap()).collect();
    assert_eq!(
        replies.iter().map(|r| r.status).collect::<Vec<_>>(),
        [200, 404, 200]
    );
    assert_eq!(replies[0].json()["name"], "left-pad");
    assert_eq!(replies[2].json()["name"], "@acme/cli");
    assert!(replies.iter().all(|r| r.header("connection").is_none()));
    assert_eq!(registry.requests().len(), 18);
}

#[test]
fn a_request_body_is_skipped_so_the_connection_stays_in_sync() {
    let registry = Registry::start(universe()).unwrap();
    let mut client = Client::connect(registry.addr());
    // The body looks like a request; it must not be parsed as one.
    let body = "GET /nope HTTP/1.1\r\n\r\n";
    client.send_raw(
        format!(
            "PUT /left-pad HTTP/1.1\r\nhost: x\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    );
    assert_eq!(client.read_reply().unwrap().status, 405);
    assert_eq!(client.get("/left-pad", &[]).status, 200);
    assert_eq!(registry.requests().len(), 2);
    assert_eq!(registry.packument_fetches("nope"), 0);
}

#[test]
fn connection_close_and_http_1_0_end_the_connection_after_the_reply() {
    let registry = Registry::start(universe()).unwrap();

    let mut closing = Client::connect(registry.addr());
    let reply = closing.get("/left-pad", &[("connection", "close")]);
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("connection"), Some("close"));
    assert_eq!(reply.json()["name"], "left-pad");
    assert!(closing.at_eof());

    let mut old = Client::connect(registry.addr());
    old.send_raw(b"GET /left-pad HTTP/1.0\r\n\r\n");
    let reply = old.read_reply().unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("connection"), Some("close"));
    assert!(old.at_eof());

    let mut kept = Client::connect(registry.addr());
    kept.send_raw(b"GET /left-pad HTTP/1.0\r\nconnection: keep-alive\r\n\r\n");
    assert_eq!(kept.read_reply().unwrap().header("connection"), None);
    assert_eq!(kept.get("/left-pad", &[]).status, 200);
}

#[test]
fn unframeable_requests_are_refused_and_the_connection_closed() {
    let registry = Registry::start(universe()).unwrap();
    let cases: [(&[u8], u16, &str); 7] = [
        (b"NOT HTTP AT ALL\r\n\r\n", 400, "malformed request line"),
        (
            b"GET /left-pad HTTP/2.0\r\n\r\n",
            400,
            "unsupported HTTP version",
        ),
        (b"GET /left-pad\r\n\r\n", 400, "malformed request line"),
        (
            b"GET /left-pad HTTP/1.1\r\nbroken header\r\n\r\n",
            400,
            "header line without a colon",
        ),
        (
            b"PUT /left-pad HTTP/1.1\r\ncontent-length: many\r\n\r\n",
            400,
            "malformed content-length",
        ),
        (
            b"PUT /left-pad HTTP/1.1\r\ncontent-length: 99999999\r\n\r\n",
            413,
            "request body too large",
        ),
        (
            b"PUT /left-pad HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n",
            501,
            "transfer-encoding request bodies are not supported",
        ),
    ];
    for (request, status, message) in cases {
        let mut client = Client::connect(registry.addr());
        client.send_raw(request);
        let reply = client.read_reply().unwrap();
        let shown = String::from_utf8_lossy(request);
        assert_eq!(reply.status, status, "{shown}");
        assert_eq!(reply.json(), json!({ "error": message }), "{shown}");
        assert_eq!(reply.header("connection"), Some("close"), "{shown}");
        assert!(client.at_eof(), "{shown}");
    }
    // Requests that parsed are logged with their refusal; bytes that never
    // parsed as a request are not.
    let statuses: Vec<u16> = registry.requests().iter().map(|r| r.status).collect();
    assert_eq!(statuses, [400, 413, 501]);

    // An oversized head is cut off rather than buffered without bound.
    let mut client = Client::connect(registry.addr());
    let huge = format!(
        "GET /left-pad HTTP/1.1\r\nx-pad: {}\r\n",
        "a".repeat(70_000)
    );
    // The server may answer and close before the whole head is written.
    let _ = client.stream.write_all(huge.as_bytes());
    match client.read_reply() {
        Ok(reply) => assert_eq!(reply.status, 400),
        // A reset that outran the 400 is also an acceptable refusal.
        Err(ReplyError::Closed) => {}
        Err(other) => panic!("{other:?}"),
    }
}

#[test]
fn clients_that_leave_early_do_not_disturb_the_server() {
    let registry = Registry::start(universe()).unwrap();

    // Hangs up in the middle of a request head.
    let mut partial = Client::connect(registry.addr());
    partial.send_raw(b"GET /left-pad HT");
    drop(partial);

    // Connects and says nothing.
    drop(Client::connect(registry.addr()));

    // Sends requests and leaves without reading the (large) replies.
    let mut universe = universe();
    universe
        .publish(
            "big",
            PackageVersion::new("1.0.0").file("blob.bin", vec![7u8; 4 * 1024 * 1024]),
        )
        .unwrap();
    let big = Registry::start(universe).unwrap();
    for _ in 0..4 {
        let mut rude = Client::connect(big.addr());
        rude.send("GET", "/big/-/big-1.0.0.tgz", &[]);
        rude.send("GET", "/big/-/big-1.0.0.tgz", &[]);
        let _ = rude.stream.shutdown(Shutdown::Both);
    }
    // Half-closes its sending side, then still expects its answer.
    let mut half = Client::connect(big.addr());
    half.send("GET", "/big/-/big-1.0.0.tgz", &[]);
    half.stream.shutdown(Shutdown::Write).unwrap();
    let reply = half.read_reply().unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(
        sha512_integrity(&reply.body),
        big.integrity("big", "1.0.0").unwrap()
    );

    // Both servers are still healthy, and dropping them does not hang.
    assert_eq!(get(registry.addr(), "/left-pad", &[]).status, 200);
    assert_eq!(get(big.addr(), "/big", &[]).status, 200);
}

#[test]
fn dropping_the_registry_closes_idle_connections_and_interrupts_slow_faults() {
    let registry = Registry::start(universe()).unwrap();

    // An idle keep-alive connection on each origin.
    let mut idle = Client::connect(registry.addr());
    assert_eq!(idle.get("/left-pad", &[]).status, 200);
    let mut idle_host = Client::connect(registry.tarball_host_addr());
    assert_eq!(
        idle_host.get("/left-pad/-/left-pad-1.3.0.tgz", &[]).status,
        200
    );
    // A request parked in a fault far longer than the test may take.
    registry.inject(
        Route::packument("left-pad"),
        Fault::Slow(Duration::from_secs(600)),
        1,
    );
    let mut parked = Client::connect(registry.addr());
    parked.send("GET", "/left-pad", &[]);
    while registry.packument_fetches("left-pad") < 2 {
        std::thread::sleep(Duration::from_millis(5));
    }
    // A client that asked for more than the socket buffers hold and then
    // stopped reading, so the server is parked in a write.
    registry
        .publish(
            "big",
            PackageVersion::new("1.0.0").file("blob.bin", vec![7u8; 16 * 1024 * 1024]),
        )
        .unwrap();
    let mut stalled = Client::connect(registry.addr());
    stalled.send("GET", "/big/-/big-1.0.0.tgz", &[]);
    while registry.tarball_fetches("big", "1.0.0") < 1 {
        std::thread::sleep(Duration::from_millis(5));
    }

    let started = Instant::now();
    drop(registry);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(30), "drop took {took:?}");

    assert!(idle.at_eof());
    assert!(idle_host.at_eof());
    assert_eq!(parked.read_reply().unwrap_err(), ReplyError::Closed);
    // Cut short, or reset outright when the platform discards what was
    // still in flight: either way the 16 MiB reply never completes.
    assert!(stalled.read_reply().is_err());
}

// ── Declaring a universe ─────────────────────────────────────────────────

#[test]
fn dist_tags_follow_npm_publish_semantics() {
    let mut universe = Universe::new();
    universe
        .publish("pkg", PackageVersion::new("1.0.0"))
        .unwrap()
        .publish("pkg", PackageVersion::new("2.0.0-rc.1").tag("next"))
        .unwrap();
    assert_eq!(universe.dist_tag("pkg", "latest"), Some("1.0.0"));
    assert_eq!(universe.dist_tag("pkg", "next"), Some("2.0.0-rc.1"));
    assert_eq!(universe.dist_tag("pkg", "missing"), None);
    assert_eq!(universe.dist_tag("missing", "latest"), None);

    // An untagged publish always takes latest, even with a lower version:
    // declaration order is what counts, as with `npm publish`.
    universe
        .publish("pkg", PackageVersion::new("0.9.0"))
        .unwrap();
    assert_eq!(universe.dist_tag("pkg", "latest"), Some("0.9.0"));
    universe.set_dist_tag("pkg", "latest", "1.0.0").unwrap();
    assert_eq!(universe.dist_tag("pkg", "latest"), Some("1.0.0"));
    assert_eq!(
        universe.versions("pkg").unwrap(),
        ["1.0.0", "2.0.0-rc.1", "0.9.0"]
    );
    assert_eq!(universe.versions("missing"), None);

    // A package published only under another tag has no latest.
    universe
        .publish("canary-only", PackageVersion::new("0.0.1").tag("canary"))
        .unwrap();
    assert_eq!(universe.dist_tag("canary-only", "latest"), None);
    assert!(universe.contains("canary-only"));
    assert!(!universe.contains("missing"));

    let registry = Registry::start(universe).unwrap();
    assert_eq!(
        get(registry.addr(), "/canary-only", &[]).json()["dist-tags"],
        json!({ "canary": "0.0.1" })
    );
    let missing_tag = get(registry.addr(), "/canary-only/latest", &[]);
    assert_eq!(missing_tag.status, 404);
}

#[test]
fn manifest_shapes_bin_string_install_scripts_and_explicit_flags() {
    let mut universe = Universe::new();
    universe
        .publish(
            "shapes",
            PackageVersion::new("1.0.0")
                // The object form is replaced by the later string form.
                .bin("ignored", "old.js")
                .bin_path("./cli.js")
                .funding(json!("https://example.test/fund"))
                .script("test", "node test.js"),
        )
        .unwrap()
        .publish(
            "shapes",
            PackageVersion::new("1.1.0")
                // And the string form by later object entries.
                .bin_path("./cli.js")
                .bin("a", "a.js")
                .bin("b", "b.js")
                .has_install_script(true)
                .peer_dependency_meta("x", json!({ "optional": false })),
        )
        .unwrap()
        .publish(
            "shapes",
            PackageVersion::new("1.2.0").script("install", "node-gyp rebuild"),
        )
        .unwrap();
    let registry = Registry::start(universe).unwrap();
    let doc = get(registry.addr(), "/shapes", &[("accept", NPM_ACCEPT)]).json();
    let versions = &doc["versions"];

    assert_eq!(versions["1.0.0"]["bin"], "./cli.js");
    assert_eq!(versions["1.0.0"]["funding"], "https://example.test/fund");
    // A non-install script does not make an install script.
    assert!(versions["1.0.0"].get("hasInstallScript").is_none());

    assert_eq!(
        versions["1.1.0"]["bin"],
        json!({ "a": "a.js", "b": "b.js" })
    );
    assert_eq!(versions["1.1.0"]["hasInstallScript"], true);
    assert_eq!(
        versions["1.1.0"]["peerDependenciesMeta"],
        json!({ "x": { "optional": false } })
    );
    assert_eq!(versions["1.2.0"]["hasInstallScript"], true);
    // Empty collections are omitted, not emitted as {} or [].
    for absent in ["dependencies", "os", "cpu", "libc", "engines", "bin"] {
        assert!(versions["1.2.0"].get(absent).is_none(), "{absent}");
    }
}

#[test]
fn invalid_declarations_are_named_errors() {
    let mut universe = Universe::new();
    let mut publish = |name: &str, version: PackageVersion| {
        universe.publish(name, version).map(|_| ()).unwrap_err()
    };
    let v = || PackageVersion::new("1.0.0");

    for name in [
        "",
        "@scope",
        "@/name",
        "@scope/",
        "a/b",
        "@a/b/c",
        "has space",
        ".hidden",
        "_private",
        "@.s/n",
        "caf\u{e9}",
        "a%2fb",
        &"x".repeat(215),
    ] {
        let err = publish(name, v());
        assert!(
            matches!(&err, RegistryError::InvalidPackageName { name: n, .. } if n == name),
            "{name:?}: {err}"
        );
    }
    for version in [
        "",
        "1",
        "1.0",
        "v1.0.0",
        "1.0.0+build",
        "01.0.0",
        "1.0.0-",
        "latest",
    ] {
        let err = publish("pkg", PackageVersion::new(version));
        assert!(
            matches!(&err, RegistryError::InvalidVersion { version: v, .. } if v == version),
            "{version:?}: {err}"
        );
    }
    for tag in ["", "1.0.0", "has space", "a/b"] {
        let err = publish("pkg", v().tag(tag));
        assert!(
            matches!(&err, RegistryError::InvalidDistTag { tag: t, .. } if t == tag),
            "{tag:?}: {err}"
        );
    }
    for path in [
        "",
        "package.json",
        "/abs.js",
        "../escape.js",
        "a/../b.js",
        "a//b.js",
        "./a.js",
        "dir/",
        "back\\slash.js",
        "nul\0.js",
        &"n".repeat(101),
    ] {
        let err = publish("pkg", v().file(path, ""));
        assert!(
            matches!(&err, RegistryError::InvalidFilePath { path: p, .. } if p == path),
            "{path:?}: {err}"
        );
    }
    for field in [
        "name",
        "version",
        "dependencies",
        "dist",
        "deprecated",
        "bin",
        "_id",
    ] {
        let err = publish("pkg", v().field(field, json!("x")));
        assert!(
            matches!(&err, RegistryError::ReservedField { field: f } if f == field),
            "{field}: {err}"
        );
    }
    for time in [
        "",
        "2024-01-01",
        "2024-01-01T00:00:00Z",
        "2024-01-01 00:00:00.000Z",
        "yesterday",
    ] {
        let err = publish("pkg", v().published_at(time));
        assert!(
            matches!(&err, RegistryError::InvalidPublishTime { time: t } if t == time),
            "{time:?}: {err}"
        );
    }
    // Nothing above was half-published.
    assert!(!universe.contains("pkg"));

    universe.publish("pkg", v()).unwrap();
    assert!(matches!(
        universe.publish("pkg", v()).map(|_| ()).unwrap_err(),
        RegistryError::DuplicateVersion { name, version } if name == "pkg" && version == "1.0.0"
    ));
    assert!(matches!(
        universe
            .set_dist_tag("pkg", "next", "2.0.0")
            .map(|_| ())
            .unwrap_err(),
        RegistryError::UnknownVersion { .. }
    ));
    assert!(matches!(
        universe
            .set_dist_tag("pkg", "1.0.0", "1.0.0")
            .map(|_| ())
            .unwrap_err(),
        RegistryError::InvalidDistTag { .. }
    ));
    assert!(matches!(
        universe
            .remove_dist_tag("pkg", "absent")
            .map(|_| ())
            .unwrap_err(),
        RegistryError::InvalidDistTag { .. }
    ));
    assert!(matches!(
        universe
            .remove_dist_tag("nope", "latest")
            .map(|_| ())
            .unwrap_err(),
        RegistryError::UnknownPackage { .. }
    ));
    assert!(matches!(
        universe
            .deprecate("pkg", "3.0.0", Some("x"))
            .map(|_| ())
            .unwrap_err(),
        RegistryError::UnknownVersion { .. }
    ));
    assert!(matches!(
        universe
            .deprecate("nope", "1.0.0", None)
            .map(|_| ())
            .unwrap_err(),
        RegistryError::UnknownPackage { .. }
    ));
    // Error messages name the offending input.
    let message = universe
        .publish("Bad Name", v())
        .map(|_| ())
        .unwrap_err()
        .to_string();
    assert!(message.contains("\"Bad Name\""), "{message}");
}
