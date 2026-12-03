// fs.watch on a single FILE: the event TYPE per action, as node's (libuv's
// uv_fs_event_t on that platform). #517 follow-up: the macOS rule that a file
// watch's own create is `change` had been applied on every platform, and
// Windows reports `rename` there -- no case pinned a file watch's type, so
// the divergence was invisible to the suite.
//
// What each action reports, per libuv's source (1.52.1 / 1.53.0) and measured
// against node: append and remove against v26.14.0 on win32-arm64 and v26.13.1
// on darwin-arm64 (10 and 25 runs per action, deterministic).
//
//   action            Windows (ReadDirectoryChangesW)   macOS (FSEvents)
//   append/rewrite    change                            change
//   remove            rename                            rename
//   create            rename                            (not asserted)
//
// Windows: FILE_ACTION_MODIFIED is UV_CHANGE; FILE_ACTION_ADDED, _REMOVED and
// both rename halves are UV_RENAME (src/win/fs-event.c). macOS: the record for
// the watched path has its rename-class flags cleared ("Created and Removed
// seem to be always set, but don't make sense"), and macOS sets the created
// flag on every record of a file, so only a create changes shape
// (src/unix/fsevents.c, the `len == 0` branch).
//
// The macOS create row is NOT asserted: node's FSEvents file watch does not
// survive the watched file's removal, so the file has to be re-created to test
// a create -- and node then reports nothing (measured on macOS 27.2.1, 5/5
// runs, 10 s past the re-creation; the re-creation and every later write are
// silent). ReadDirectoryChangesW's watch does survive, so the create row is
// asserted on Windows only, where the action is a create-after-remove and
// reports `change+rename` (a write is two records there: the file's creation
// and its content change).
//
// The distinct TYPES are printed, never a count or an order: the OS decides
// how many events a burst becomes and in what order they arrive. Each check
// waits out the watcher's own latency after the first event, then reports the
// set of types that action produced. `remove` and `create` are reported
// separately, with the file settled between them, so each action's set is its
// own.
//
// Linux is not covered here: inotify maps one record to one event already and
// the same rows hold, but this case's watcher is the `notify`/FSEvents path;
// the Linux rows are 421/422's.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const root = fs.mkdtempSync(path.join(os.tmpdir(), "oam-692-"));
const file = path.join(root, "watched.txt");
fs.writeFileSync(file, "0");
// Settle: a watcher started immediately after the write can be told the
// file's own creation (FSEvents replays it; ReadDirectoryChangesW does not),
// which would land in the first action's set.
await sleep(400);

const seen = [];
const watcher = fs.watch(file);
watcher.on("change", (type) => seen.push(type));
// The stream starts asynchronously on both backends.
await sleep(400);

// One action's distinct event types: run it, wait for at least one event,
// then wait out the backend's latency for any second record of the same
// action.
async function types(action) {
  seen.length = 0;
  action();
  for (let i = 0; i < 50 && seen.length === 0; i++) await sleep(100);
  if (seen.length === 0) throw new Error("no event for the action");
  await sleep(500);
  return [...new Set(seen)].sort().join("+");
}

console.log(`append: ${await types(() => fs.appendFileSync(file, "a"))}`);

// Delete, settle so its own event is the remove's alone.
console.log(`remove: ${await types(() => fs.unlinkSync(file))}`);
await sleep(400);
if (process.platform === "win32") {
  console.log(`create: ${await types(() => fs.writeFileSync(file, "x"))}`);
} else {
  // Only ReadDirectoryChangesW's watch survives the watched file's removal.
  // node's FSEvents file watch ends at the removal: the re-creation and every
  // later write report nothing (measured on macOS 27.2.1 under node v26.13.1,
  // 5/5 runs, waiting 10 s past the re-creation). inotify watches the inode the
  // same way, so Linux is not asserted either (its rows are 421/422's). oam's
  // watch survives the removal on macOS (it reports the re-creation), which is
  // a divergence of its own, recorded in docs/node-divergences.md.
  console.log("create: not asserted (node's file watch ends at the removal)");
}

watcher.close();
fs.rmSync(root, { recursive: true, force: true });
