//! Nothing a caller can pass makes the parsers panic, recurse without bound
//! or hang: versions, ranges and specs arrive from `package.json` files,
//! lockfiles, registries and the command line, none of which oam controls.
//!
//! The inputs are generated from fixed seeds, so a failure reproduces.

use oam_pkg::semver::{
    Options, Range, Version, intersects, max_satisfying, min_satisfying, subset, valid, valid_range,
};
use oam_pkg::spec::{Platform, Spec, registry_path, scope_of, validate_name};

/// xorshift64*: small, deterministic, good enough to spread bytes around.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

const OPTION_SETS: [Options; 4] = [
    Options {
        loose: false,
        include_prerelease: false,
    },
    Options {
        loose: true,
        include_prerelease: false,
    },
    Options {
        loose: false,
        include_prerelease: true,
    },
    Options {
        loose: true,
        include_prerelease: true,
    },
];

/// Put `input` through every public entry point. Returns how many of them
/// accepted it, so callers can check the inputs were not all rejected at
/// the door.
fn exercise(input: &str, with_relations: bool) -> usize {
    let mut accepted = 0;
    let probes: Vec<Version> = ["0.0.0-0", "1.2.3", "1.2.3-beta.1", "2.0.0", "10.20.30"]
        .iter()
        .filter_map(|v| Version::parse(v).ok())
        .collect();
    assert_eq!(probes.len(), 5);

    for loose in [false, true] {
        match Version::parse_with(input, loose) {
            Ok(version) => {
                accepted += 1;
                let printed = version.to_string();
                assert_eq!(Version::parse_loose(&printed), Ok(version.clone()));
                assert_eq!(valid(input, loose), Some(version.normalized()));
                for probe in &probes {
                    let _ = version.compare(probe);
                    let _ = version.compare_build(probe);
                }
            }
            Err(error) => {
                assert!(!error.to_string().is_empty());
                assert_eq!(valid(input, loose), None);
            }
        }
    }

    for options in OPTION_SETS {
        match Range::parse_with(input, options) {
            Ok(range) => {
                accepted += 1;
                assert_eq!(range.raw(), input);
                let normalized = range.to_string();
                assert_eq!(
                    valid_range(input, options).is_some_and(|v| v == "*"),
                    normalized.is_empty()
                );
                for probe in &probes {
                    let _ = range.satisfied_by(probe);
                }
                let _ = max_satisfying(&probes, &range);
                let _ = min_satisfying(&probes, &range);
                if with_relations {
                    let other = Range::parse_with("^1.2.0 || >=2.0.0-rc.1 <3", options)
                        .expect("a valid range");
                    let _ = intersects(&range, &other);
                    let _ = intersects(&other, &range);
                    let _ = subset(&range, &other);
                    let _ = subset(&other, &range);
                    assert!(subset(&range, &range));
                }
            }
            Err(error) => {
                assert!(!error.to_string().is_empty());
                assert_eq!(valid_range(input, options), None);
            }
        }
    }

    let validation = validate_name(input);
    if validation.valid_as_new_name() {
        assert!(validation.valid_for_install());
    }
    for problem in validation.errors().iter().chain(validation.warnings()) {
        assert!(!problem.to_string().is_empty());
    }
    let _ = registry_path(input);
    let _ = scope_of(input);

    for platform in [Platform::Posix, Platform::Windows] {
        for result in [
            Spec::parse(input, platform),
            Spec::resolve("some-name", input, platform),
            Spec::resolve(input, "^1.0.0", platform),
        ] {
            match result {
                Ok(spec) => {
                    accepted += 1;
                    assert!(!spec.kind().name().is_empty());
                    let _ = spec.to_string();
                    let _ = spec.fetch_spec();
                    let _ = spec.escaped_name();
                    let _ = spec.scope();
                }
                Err(error) => assert!(!error.to_string().is_empty()),
            }
        }
    }
    accepted
}

#[test]
fn arbitrary_byte_strings_never_panic() {
    let mut rng = Rng(0x0A11_C0DE_5EED_0001);
    let mut accepted = 0;
    for _ in 0..6_000 {
        let length = rng.below(48);
        let bytes: Vec<u8> = (0..length).map(|_| rng.next() as u8).collect();
        // The API takes `&str`; arbitrary bytes reach it the way they would
        // from a file, through lossy decoding. Exact UTF-8 is covered when
        // the bytes happen to be valid, and by the next test.
        let input = String::from_utf8_lossy(&bytes);
        accepted += exercise(&input, true);
    }
    // Random bytes are nearly always garbage; that some are not shows the
    // accepting paths ran as well.
    assert!(accepted > 0);
}

#[test]
fn grammar_shaped_noise_never_panics() {
    // Fragments of the real grammars, glued at random: far likelier than raw
    // bytes to get deep into a parser before going wrong.
    const TOKENS: &[&str] = &[
        "0",
        "1",
        "2",
        "9",
        "10",
        "007",
        "9007199254740991",
        "9007199254740992",
        "99999999999999999999",
        "999999999999999999999",
        ".",
        ".",
        ".",
        "-",
        "-",
        "+",
        "x",
        "X",
        "*",
        "^",
        "~",
        "~>",
        ">",
        "<",
        "=",
        ">=",
        "<=",
        "||",
        " ",
        " ",
        "  ",
        "\t",
        "\n",
        " - ",
        "v",
        "a",
        "alpha",
        "beta.1",
        "-0",
        "1.2.3",
        "0.0.0",
        "@",
        "@scope/",
        "/",
        "\\",
        ":",
        "#",
        "npm:",
        "file:",
        "git+",
        "ssh://",
        "https://",
        "github:",
        "github.com",
        "user/repo",
        "workspace:",
        ".tgz",
        ".git",
        "semver:",
        "path:",
        "::",
        "%",
        "%5E",
        "%zz",
        "?",
        "~/",
        "..",
        "C:",
        "\u{00a0}",
        "\u{feff}",
        "\u{2028}",
        "\u{e9}",
        "\u{1F600}",
        "\u{0}",
        "_",
        "!",
        "(",
        "foo",
        "Foo",
        "node_modules",
    ];
    let mut rng = Rng(0x0A11_C0DE_5EED_0002);
    let mut accepted = 0;
    for _ in 0..12_000 {
        let count = 1 + rng.below(9);
        let input: String = (0..count)
            .map(|_| TOKENS[rng.below(TOKENS.len())])
            .collect();
        accepted += exercise(&input, true);
    }
    assert!(accepted > 5_000, "only {accepted} acceptances");
}

#[test]
fn enormous_inputs_cost_time_not_stack() {
    // Each of these, repeated, drives one loop or one would-be recursion in
    // a parser as far as it will go.
    const UNITS: &[&str] = &[
        "v",
        "=",
        " ",
        "1",
        "0",
        "9",
        "1.",
        ".1",
        "x.",
        "*",
        "^",
        "~",
        "~> ",
        ">",
        "<",
        ">=",
        "-",
        "+",
        "+a.",
        ".a",
        "-a",
        "a",
        "||",
        " || ",
        "1 || ",
        "1.2.3 ",
        "1.2.3 - ",
        ">1 ",
        "^1 ",
        "1.x ",
        "* ",
        "a@npm:",
        "npm:",
        "@",
        "/",
        "\\",
        "#",
        "::",
        "a::",
        "semver:",
        "%",
        "%41",
        ":",
        "a:",
        "git+",
        "file:",
        "../",
        "user/repo#",
        ".tgz",
        "\u{00a0}",
        "\u{1F600}",
    ];
    for unit in UNITS {
        let input = unit.repeat(120_000 / unit.len());
        // Relations between ranges are quadratic in the number of
        // alternatives by definition; they are exercised at sane sizes above.
        exercise(&input, false);
        // And with a valid head or tail, so the parser commits before it
        // meets the bulk.
        exercise(&format!("1.2.3{input}"), false);
        exercise(&format!("foo@{input}"), false);
        exercise(&format!("{input}1.2.3"), false);
    }
}
