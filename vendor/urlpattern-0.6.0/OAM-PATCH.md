# urlpattern 0.6.0, vendored unmodified

This directory is urlpattern **0.6.0** exactly as published on crates.io:
the Deno authors' implementation of the WHATWG URLPattern standard
(upstream https://github.com/denoland/rust-urlpattern), which oam's
`URLPattern` (global and `url.URLPattern`) is built on
(`crates/oam_engine/src/urlpattern_ops.rs`). The root `Cargo.toml` swaps it
in with `[patch.crates-io]`.

- **Why it is vendored:** to remove oam's crates.io dependency on a
  Deno-owned crate. It was the last one in the build graph once oam linked
  V8 through its own fork (`oam_v8`, #514), and `scripts/lib/deno-free.sh`
  (the deno-free gate, `scripts/ci-local.sh` step 11) refuses a Deno-owned
  registry crate. A path dependency in this repository is code oam reviews
  and ships from its own tree; nothing is fetched from a Deno-owned package.
- **No change to the code:** `OAM-PATCH.diff` is empty. Every file here,
  `LICENSE` and the crate's own `Cargo.lock`, `.gitignore`, `.github/` and
  `rust-toolchain.toml` included, is byte for byte the published crate.
- **License and attribution:** MIT, "Copyright (c) 2021 the Deno authors"
  (`LICENSE`, kept as published). A path dependency still reaches
  `cargo about`: `THIRD_PARTY_LICENSES.md` lists `urlpattern 0.6.0` under
  MIT with that notice, as it did when the crate came from crates.io, and
  ships with every release.
- **Upstream:** `urlpattern-0.6.0.crate`, sha256
  `df16f50ef4cc145211879a3867ba757076b25dfee812040dcb0658bd9ae7904b`
  (`OAM-PATCH.sha256`), the checksum Cargo.lock recorded before the swap; a
  path dependency gets none.
- **The gate:** `scripts/check-vendor.sh` (`scripts/ci-local.sh` step 11),
  as for every crate under `vendor/`: the published crate plus the (empty)
  `OAM-PATCH.diff` must equal this directory byte for byte. There is no
  `OAM-PATCH.features`, so `--build` does not compile it: that check exists
  to catch a patch that breaks a feature set, and there is no patch.
  This directory is outside the workspace (no fmt, clippy or tests) and
  outside the unsafe-budget scan. urlpattern has no `unsafe` code and no
  build script.
- **Its warnings:** as a path dependency it is no longer under cargo's
  `--cap-lints` for registry crates, so a build shows the three warnings
  rustc 1.100 gives the published code (`mismatched_lifetime_syntaxes`:
  `constructor_parser.rs:118`, `parser.rs:355`, `tokenizer.rs:127`). They
  are upstream's and left as published; they do not fail clippy's
  `-D warnings` (step 3), which applies to workspace members only. Fixing
  them is a patch like any other (below), and the reason to stop calling
  this copy unmodified.

## Updating it

To move to a newer urlpattern release:

1. Fetch it (`cargo update -p urlpattern` with this entry removed from
   `[patch.crates-io]`, or `cargo fetch` with the new version in a scratch
   manifest) so its `.crate` is in cargo's download cache.
2. Replace this directory with the unpacked crate, named
   `vendor/urlpattern-<version>/` (`tar -xzf <crate> --strip-components=1`),
   and keep the three `OAM-PATCH.*` files: `OAM-PATCH.sha256` gets the new
   `.crate`'s sha256, `OAM-PATCH.diff` stays empty.
3. Point the `[patch.crates-io]` entry at the new directory and run
   `cargo update -p urlpattern`.
4. `git add -f` the crate's own `Cargo.lock`: its `.gitignore` ignores it,
   and `scripts/check-vendor.sh` compares the whole published crate.
5. Run `scripts/check-vendor.sh --build` and regenerate
   `THIRD_PARTY_LICENSES.md` (`cargo about generate about.hbs -o
   THIRD_PARTY_LICENSES.md`).

A change to the code itself goes in as a patch, the way `vendor/hyper-1.10.1/`
and `vendor/notify-8.2.0/` carry theirs: edit here, `scripts/check-vendor.sh
--regen`, and document each item in this file.
