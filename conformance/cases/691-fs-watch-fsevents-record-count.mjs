// fs.watch on macOS: one FSEvents record is one event, as libuv's
// uv__fsevents_event_cb makes it (#517).
//
// FSEvents reports one record per action, with a SET of flags: touching a new
// file in a watched directory is a single record
// `ItemCreated | ItemModified | ItemXattrMod | ItemIsFile`. libuv turns the
// whole record into one event; notify 8.2.0 pushed one event per flag, so oam
// reported `rename` and then `change` for that same record -- one extra event
// per write. The vendored notify is patched to libuv's rule
// (vendor/notify-8.2.0/OAM-PATCH.md item 4); this case is the guard.
//
// Only the COUNT per action is printed, never the event type. The type is not
// portable even under node alone: on macOS a modify's record usually carries
// the created flag (`rename`), but sometimes does not (`change`) -- measured
// on macOS 27.2.1 under node v26.13.1, 15 runs of one cell: 14 `rename`, 1
// `change`. node's own type for the modify and the rewrite therefore has no
// stable expectation to assert, while its count does: exactly one event per
// action, in 25 runs per action. The differential compares this stdout between
// node and oam on one host, so a count of 2 for any action fails the case --
// which is what oam printed before the patch, and what #517 is.
//
// Two watch shapes, because libuv applies two rules and the vendored patch
// mirrors both. A DIRECTORY watch: every record for an item action carries a
// rename-class flag, so each action is one event naming the entry it touched.
// A FILE watch: libuv clears the rename-class flags for the watched path
// itself ("Created and Removed seem to be always set, but don't make sense"),
// so a write to the watched file is one `change`. Both are counted here; the
// TYPES are 692's.
//
// The drain is measured, not assumed: after the first event naming the file,
// the case waits out FSEvents' own latency (a split record's events arrive
// together) and counts what else arrived for that same action.
//
// This is an FSEvents detail: on Windows and Linux a create is `rename` +
// `change` and a modify is `change`, so the counts are asserted on darwin only
// and the other hosts print the same placeholder under both runtimes (the
// differential compares stdout, and both run the same branch). The other
// hosts' counts are NOT covered elsewhere: 421 and 422 print names and
// booleans, never a count.
//
// Only events naming the watched directory's own entries are counted, never
// one naming the watched directory itself: FSEvents replays a fresh
// directory's own creation to a watcher started right after mkdir (measured
// 2026-10-21), and the directory here is created and settled before the watch
// starts.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

if (process.platform !== "darwin") {
  // Windows (ReadDirectoryChangesW) and Linux (inotify) map one OS record to
  // one event already; their counts are a different shape and no case asserts
  // them (421/422 print names and booleans, not counts).
  console.log("fsevents record count: darwin only");
  process.exit(0);
}

const root = fs.mkdtempSync(path.join(os.tmpdir(), "oam-691-"));
const dir = path.join(root, "watched");
fs.mkdirSync(dir);
// Settle so the watched directory's own creation is not replayed into the
// stream (see the header); the watch then starts on a quiet directory.
await sleep(400);

// Resolves once `seen` has grown past `from`; rejects after `ms`.
function growth(seen, from, ms) {
  return new Promise((resolve, reject) => {
    const end = Date.now() + ms;
    const poll = setInterval(() => {
      if (seen.length > from) {
        clearInterval(poll);
        resolve();
      } else if (Date.now() > end) {
        clearInterval(poll);
        reject(new Error(`no event within ${ms} ms`));
      }
    }, 10);
  });
}

// One action's events: wait for the first, then wait out FSEvents' latency and
// report how many that action produced, of the names `want` accepts.
async function count(seen, action, want = () => true) {
  const before = seen.length;
  action();
  await growth(seen, before, 5000);
  await sleep(300);
  return seen.slice(before).filter(want).length;
}

// --- a directory watch: one event per action, naming the entry it touched ---
const seen = [];
const watcher = fs.watch(dir);
watcher.on("change", (type, filename) => {
  if (filename !== null) seen.push(String(filename));
});
const file = path.join(dir, "new.txt");
const isFile = (name) => name === "new.txt";

console.log(`create: ${await count(seen, () => fs.writeFileSync(file, "x"), isFile)}`);
console.log(`modify: ${await count(seen, () => fs.appendFileSync(file, "y"), isFile)}`);
console.log(`rewrite: ${await count(seen, () => fs.writeFileSync(file, "z"), isFile)}`);
console.log(`remove: ${await count(seen, () => fs.rmSync(file), isFile)}`);

// A rename inside the watched directory. Either name is accepted: which of the
// two the backend reports is its own detail, and node sees the same records, so
// the count is the assertable part here as everywhere else in this case.
const from = path.join(dir, "a.txt");
const to = path.join(dir, "b.txt");
const beforeCreate = seen.length;
fs.writeFileSync(from, "x");
await growth(seen, beforeCreate, 5000); // the create's own event, settled
await sleep(300);
const isRenamed = (name) => name === "a.txt" || name === "b.txt";
console.log(`rename: ${await count(seen, () => fs.renameSync(from, to), isRenamed)}`);
watcher.close();

// --- a file watch: one event per action too (libuv's second rule) ---
const watched = path.join(root, "watched.txt");
fs.writeFileSync(watched, "0");
// Settle: a watcher started immediately after the write can be told the file's
// own creation (FSEvents replays it), which would land in the first action.
await sleep(400);
const fileSeen = [];
const fileWatcher = fs.watch(watched);
fileWatcher.on("change", (type) => fileSeen.push(type));
// The stream starts asynchronously.
await sleep(400);

console.log(`file append: ${await count(fileSeen, () => fs.appendFileSync(watched, "a"))}`);
console.log(`file rewrite: ${await count(fileSeen, () => fs.writeFileSync(watched, "b"))}`);
fileWatcher.close();

fs.rmSync(root, { recursive: true, force: true });
