// fs.watch on a single FILE: does the watcher follow the file to its new name?
//
// #517 follow-up. docs/node-divergences.md records that node follows a watched
// file -- after `rename a.txt b.txt`, node reports the rename naming `b.txt`
// and then reports writes to `b.txt` -- while oam's watcher stays rooted at the
// path it was given, so it names `a.txt` and sees nothing after the rename.
// Nothing measured it, so the divergence could neither be noticed if fixed nor
// caught if it drifted into a different one.
//
// A node-differential case cannot ASSERT a divergence: it runs the same script
// under both runtimes on one host and requires byte-identical stdout, so a line
// carrying the two different answers would fail the leg. What this case does
// instead is assert the shape where the two AGREE and print a fixed placeholder
// where they do not -- the pattern 692 uses for the macOS create row.
//
// Measured ground truth (the reason the assertion is Windows-only):
//
//   host            rename names   write to new   write to old
//   win32-arm64     a.txt (old)    no             yes
//   darwin-arm64    node: b.txt (new), yes, no     <- node follows the file
//                   oam:  a.txt (old), no,  yes    <- oam does not (divergence)
//
// Windows: ReadDirectoryChangesW reports the watched file's rename once, naming
// the old path, and the watch stays on that path -- so a later write to the new
// name is silent and a write to the old name is reported. node and oam agree
// exactly (measured on win32-arm64 2026-12-02 under node v26.14.0 and oam
// 0.23.0, 5/5 runs each, deterministic), so the three lines are asserted there.
//
// macOS: FSEvents follows the file, so node and oam answer differently and the
// rows are not asserted. The Windows assertion is still worth having: it pins
// that NEITHER runtime follows on Windows, so an implementation that made
// "follow the file" generic would fail here rather than silently diverge.
//
// Linux is not asserted: inotify watches the inode, which a rename does not
// change, so both runtimes keep reporting writes to the new name -- a third
// shape, and unmeasured here (the Linux rows are 421/422's).
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const root = fs.mkdtempSync(path.join(os.tmpdir(), "oam-693-"));
const a = path.join(root, "a.txt");
const b = path.join(root, "b.txt");
fs.writeFileSync(a, "0");
// Settle: a watcher started immediately after the write can be told the file's
// own creation, which would land in the rename's set.
await sleep(400);

const seen = [];
const watcher = fs.watch(a);
watcher.on("change", (type, filename) => {
  if (filename !== null) seen.push(String(filename));
});
// The stream starts asynchronously on both backends.
await sleep(400);

// Resolve once at least one event has arrived, or after `ms` (an action that
// is silent on this backend is a legitimate answer, not a failure).
async function settle(ms) {
  for (let i = 0; i < ms / 50 && seen.length === 0; i++) await sleep(50);
  await sleep(400); // the backend's latency for any second record
}

if (process.platform !== "win32") {
  // node follows the file on macOS and oam does not, so the two runtimes print
  // different answers here and the rows cannot be asserted (see the header).
  console.log(
    "file rename follow: not asserted (node follows the watched file on macOS; oam does not -- docs/node-divergences.md)",
  );
  watcher.close();
  fs.rmSync(root, { recursive: true, force: true });
  process.exit(0);
}

// 1. The rename: which name does the event carry?
fs.renameSync(a, b);
await settle(5000);
console.log(`rename names the new path: ${seen.some((n) => n === "b.txt")}`);

// 2. A write to the NEW name: does it reach a watcher started on the old one?
seen.length = 0;
fs.writeFileSync(b, "1");
await settle(1000);
console.log(`write to the new name arrives: ${seen.length > 0}`);

// 3. A write to the OLD name: the watch is still rooted there, so it does.
seen.length = 0;
fs.writeFileSync(a, "2");
await settle(5000);
console.log(`write to the old name arrives: ${seen.length > 0}`);

watcher.close();
fs.rmSync(root, { recursive: true, force: true });
