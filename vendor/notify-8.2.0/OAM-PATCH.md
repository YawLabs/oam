# notify 8.2.0, patched for oam

This directory is notify **8.2.0** as published on crates.io, plus four
changes that oam's `fs.watch` needs to behave as node's does
(`crates/oam_core/src/fs_watch.rs`): three to its Windows backend
(`src/windows.rs`) and one to its macOS backend (`src/fsevent.rs`). The root
`Cargo.toml` swaps it in with `[patch.crates-io]`.

- **Upstream:** `notify-8.2.0.crate`, sha256
  `4d3d07927151ff8575b7087f245456e549fea62edf0ec4e565a5ee50c8402bc3`
  (`OAM-PATCH.sha256`), the checksum Cargo.lock recorded before the swap.
- **The patch:** `OAM-PATCH.diff`, against the unpacked crate.
- **The gate:** `scripts/check-vendor.sh` (`scripts/ci-local.sh` step 11),
  as for every crate under `vendor/`: the published crate plus
  `OAM-PATCH.diff` must equal this directory byte for byte, and with
  `--build` it must compile warning-free with each feature set in
  `OAM-PATCH.features`. This directory is outside the workspace and the
  unsafe-budget scan. The patch adds no `unsafe` block: item 1's new code runs
  inside the existing `handle_event` completion routine, and item 4 only reads
  the record's flags (the `unsafe` FSEvents callback around it is upstream's).
  After an edit here, `scripts/check-vendor.sh --regen` rewrites the diff.
- **No gate runs this crate's own tests.** `translate_flags` (item 4) is a pure
  function over `StreamFlags` and is unit-testable without a live FSEvents
  stream, but nothing could run such a test: this directory is outside the
  workspace, so `cargo test --workspace` never reaches it, and
  `check-vendor.sh --build` runs `cargo check`, not `cargo test`. Running the
  crate's tests needs its dev-dependencies (`insta`, `nix`, `tempfile`) and its
  optional `flume`, which the workspace lockfile does not carry -- offline
  resolution fails on `flume`'s yanked `spin 0.9.8` (measured 2026-12-02). So
  item 4 is guarded only by conformance cases 691/692/693, which run on the
  macOS leg. A unit test here would need `check-vendor.sh` to gain a test mode
  with a lockfile of its own; until then it would be dead code.

## The diff

1. **A watch the OS ends is reported.** When ReadDirectoryChangesW completes
   with `ERROR_ACCESS_DENIED` for a directory that no longer exists (the
   watched directory, or a watched file's directory, was deleted), and on
   any error the backend does not know, 8.2.0 drops the watch without
   telling the event handler. oam's watcher then never learned the watch had
   ended: no 'error' for a watched file whose directory went (node emits
   `EPERM`), and no event for a deleted watched directory. The patch sends
   the handler `Err(io::Error::from_raw_os_error(code))`, with the
   directory's path, before it drops the watch.
2. **An overflow is a rescan.** ReadDirectoryChangesW reports that it
   discarded notifications by completing successfully with zero bytes, or
   with `ERROR_NOTIFY_ENUM_DIR`. 8.2.0 ignored the byte count, parsed the
   zeroed buffer and emitted nothing, so an overflow was lost silently. The
   patch emits one `EventKind::Other` event flagged `Flag::Rescan`, after
   re-arming the read, which oam reports as node's `rename` with a `null`
   filename. This is `completion_rescan_event` from notify 9.0.0-rc.5,
   backported unchanged.
3. **Last-access changes are watched.** The notify filter gains
   `FILE_NOTIFY_CHANGE_LAST_ACCESS`, which libuv's filter
   (`src/win/fs-event.c`) has and node reports as `change`.
4. **One FSEvents record is one event, libuv's rule (macOS).** 8.2.0's
   `translate_flags` pushes one `Event` per flag set on a record, so a record
   flagged created *and* modified -- which is what macOS writes for an ordinary
   file write -- reaches oam's watcher as a `rename` and then a `change`.
   libuv's `uv__fsevents_event_cb` (`src/unix/fsevents.c`) turns each record
   into exactly one callback instead. The patch makes `translate_flags` do the
   same for any record that names an item, keeping the record's shape (created
   / removed / renamed / a bare modify) as the event kind, because oam's
   `fs.watch` needs that distinction to reproduce libuv's two rules.
   Measured on macOS 27.2.1 (arm64), node v26.13.1, 25 runs per action per
   runtime; the flags are FSEvents' own, dumped with the stream flags libuv
   uses (`NoDefer | FileEvents`, latency 0):

   | action (directory, or file, watch) | record flags | node reports |
   |---|---|---|
   | new file in the watched dir | `Created\|Modified\|XattrMod\|IsFile` | one `rename` |
   | append to a file | `Created\|Modified\|XattrMod\|IsFile` | one `rename` |
   | rewrite a file | `Created\|InodeMetaMod\|Modified\|XattrMod\|IsFile` | one `rename` |
   | chmod a file | `Created\|Modified\|ChangeOwner\|XattrMod\|IsFile` | one `rename` |
   | remove a file | `Created\|Removed\|Modified\|XattrMod\|IsFile` | one `rename` |
   | rename a file | `Created\|Renamed\|Modified\|XattrMod\|IsFile` | one `rename` |
   | the watched dir's own creation | `Created\|InodeMetaMod\|Modified\|XattrMod\|IsDir` | one `rename` |

   Before the patch oam reported two events for each of those. libuv reports a
   record as `UV_RENAME` when a rename-class flag is set (created, removed,
   renamed -- its `kFSEventsRenamed`), so a directory watch sees one `rename`
   for every row above; the mac release leg's `fs_watch` test saw the watched
   directory's own creation as `rename` *and* `change` (issue #517).
   libuv *also* reports the watched file's own records as `UV_CHANGE`: its
   callback clears the rename-class flags when the record's path is the watched
   path itself, and macOS sets `Created` on every record of a file, so a file
   watch reports append, rewrite, chmod and touch as `change` (measured with
   libuv 1.53.0 directly: one `change` for each; a rename or removal of the
   watched file is the exception, reported as `rename`). oam's `translate`
   (`crates/oam_core/src/fs_watch/notify_backend.rs`) applies that second rule
   from the kind this patch preserves. The detail 8.2.0 carries beyond the four
   shapes -- attribute changes as `Modify(Metadata(..))`, a mount as
   `Create(CreateKind::Other)` -- libuv discards, so oam's `fs.watch` discards
   it too; keeping it would be a divergence of its own. A record naming no item
   (a mount, a root change, an own-process flag alone) still takes the code
   below the patch, as published.

## Remove it when

A stable notify release reports a watch the OS ends (item 1) and an overflow
(item 2) on Windows, watches last-access changes or lets the caller add
them (item 3), and turns one FSEvents record into one event (item 4). notify
9.0.0-rc.5 has item 2 and, for a deleted watched directory, an
`EventKind::Remove` event in place of item 1; oam's `forward()` would need to
read that event instead. Item 4 is what libuv does, and notify has no
equivalent of `kFSEventsRenamed` today (its `EventKind` keeps the detail, and
a consumer cannot tell which flags shared one record). To remove it:

1. Delete this directory.
2. Delete the `notify` entry under `[patch.crates-io]` in the root
   `Cargo.toml` (and the `exclude = ["vendor"]` line if nothing else is
   vendored).
3. Run `cargo update -p notify`.
