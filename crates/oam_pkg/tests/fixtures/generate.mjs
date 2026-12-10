#!/usr/bin/env node
// Regenerates the fixture corpus in this directory.
//
// MAINTAINER-ONLY, DEV-TIME TOOL. Nothing in oam, its tests or its gate runs
// this script: the tests read the checked-in data and never touch node, npm
// or the network. It exists so the corpus has a recorded, repeatable origin.
//
// What it produces (all written by the real npm CLI, or by node's own
// Intl.Collator, on the machine that runs it):
//
//   lock/<case>/package.json        the input manifest
//   lock/<case>/package-lock.json   `npm install --package-lock-only`
//   edit/<case>/before.json         package.json before an npm command
//   edit/<case>/before.lock.json    its lockfile before the command
//   edit/<case>/after.json          package.json after the command
//   edit/<case>/after.lock.json     the lockfile after the command
//   collation/en.json               strings in Intl.Collator('en') order
//   MANIFEST.json                   tool versions and the command per case
//
// Usage:  node generate.mjs
//
// It needs network access to the public npm registry and works in a scratch
// directory under the OS temp dir, which it removes afterwards. Regenerating
// at a later date changes the data wherever a dependency range now resolves
// to a newer release; that is expected, and the tests do not pin versions.
// The directory name of each scratch project is the case name, because npm
// writes it into a lockfile whose package.json has no "name".

import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'oam-pkg-fixtures-'));
// Two empty config files (npm refuses to load one file as both): the
// maintainer's own npm settings must not shape the corpus.
const userRc = path.join(scratch, 'user.npmrc');
const globalRc = path.join(scratch, 'global.npmrc');
fs.writeFileSync(userRc, '');
fs.writeFileSync(globalRc, '');

const NPM_FLAGS = [
  '--package-lock-only',
  '--ignore-scripts',
  '--no-audit',
  '--no-fund',
  '--loglevel=error',
  '--registry=https://registry.npmjs.org/',
  `--userconfig=${userRc}`,
  `--globalconfig=${globalRc}`,
];

function npm(cwd, args) {
  const all = [...args, ...NPM_FLAGS];
  // `shell: true` because npm is a .cmd shim on Windows; every argument here
  // is a literal from this file, never external input.
  execFileSync('npm', all, { cwd, stdio: ['ignore', 'ignore', 'inherit'], shell: true });
}

function tool(cmd) {
  return execFileSync(cmd, ['--version'], { shell: true }).toString().trim();
}

// Serialises a manifest the way a styled, pre-existing file would look.
function styled(obj, { indent = 2, eol = '\n' } = {}) {
  return (JSON.stringify(obj, null, indent) + '\n').replace(/\n/g, eol);
}

function freshDir(group, name) {
  const dir = path.join(scratch, group, name);
  fs.mkdirSync(dir, { recursive: true });
  return dir;
}

function outDir(group, name) {
  const dir = path.join(here, group, name);
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(dir, { recursive: true });
  return dir;
}

const manifest = {
  generator: 'generate.mjs',
  node: process.version,
  npm: tool('npm'),
  icu: process.versions.icu,
  cldr: process.versions.cldr,
  unicode: process.versions.unicode,
  flags: NPM_FLAGS.filter((f) => !f.includes('config=')),
  lock: {},
  edit: {},
};

// ── Lockfile corpus ─────────────────────────────────────────────────────

const lockCases = {
  // Plain production dependencies, and an alias (`name` differs from key).
  plain: {
    pkg: {
      name: 'fixture-plain',
      version: '1.0.0',
      license: 'MIT',
      dependencies: { 'is-number': '^7.0.0', ms: '2.1.3', millis: 'npm:ms@2.0.0' },
    },
  },
  // dev, optional, devOptional and peer flags; a deprecated package; bin.
  flags: {
    pkg: {
      name: 'fixture-flags',
      version: '0.1.0',
      dependencies: { 'use-sync-external-store': '^1.2.0' },
      devDependencies: { 'left-pad': '1.3.0', semver: '^7.5.0', debug: '4.3.4' },
      optionalDependencies: { ms: '2.1.2', fsevents: '2.3.3' },
    },
  },
  // Platform packages: os / cpu / libc lists, hasInstallScript, funding,
  // engines, license, scoped names.
  platform: {
    pkg: {
      name: 'fixture-platform',
      version: '2.0.0',
      dependencies: { '@parcel/watcher': '2.4.1' },
    },
  },
  // Nested duplicate versions, an uppercase name, bins, and siblings whose
  // names differ from a nesting parent by '-' and by nothing.
  nested: {
    pkg: {
      name: 'fixture-nested',
      version: '1.0.0',
      dependencies: {
        JSONStream: '1.3.5',
        debug: '2.6.9',
        'debug-log': '*',
        debuglog: '*',
        ms: '2.1.3',
        through: '1.1.2',
      },
    },
  },
  // Names chosen to separate a locale-aware sort from a byte-order sort.
  sort: {
    pkg: {
      name: 'fixture-sort',
      version: '1.0.0',
      dependencies: {
        '2-thenable': '*',
        '7zip-bin': '*',
        '@sindresorhus/is': '4.6.0',
        '@types/ms': '*',
        '@types/q': '*',
        Base64: '*',
        JSONStream: '1.3.5',
        Q: '*',
        'base-64': '*',
        base64: '*',
        'base64-js': '*',
        base64_js: '*',
        'es6-promise': '*',
        'is-number': '*',
        'is-number-like': '*',
        is_number: '*',
        isnumber: '*',
        'json-parse': '*',
        json_parse: '*',
        jsonparse: '*',
        jsonstream: '*',
        'lodash-es': '*',
        'lodash._reinterpolate': '*',
        'lodash.merge': '*',
        'object-assign': '*',
        objectassign: '*',
        q: '*',
        string_decoder: '*',
      },
    },
  },
  // Dependencies named after the keys npm's lockfile writer orders first in
  // EVERY object: they do not sort alphabetically inside the root entry.
  prefkeys: {
    pkg: {
      name: 'fixture-prefkeys',
      version: '1.0.0',
      dependencies: {
        dependencies: '*',
        integrity: '*',
        name: '*',
        packages: '*',
        requires: '*',
        resolved: '*',
        version: '*',
        ms: '2.1.3',
      },
    },
  },
  // Names that are JavaScript array indices: a JS object lists those first,
  // in numeric order, whatever order they were inserted in -- so npm's
  // sorted maps do too.
  intkeys: {
    pkg: {
      name: 'fixture-intkeys',
      version: '1.0.0',
      dependencies: { 0: '*', 10: '*', 100: '*', 42: '*', 7: '*', '7zip-bin': '*', ms: '2.1.3' },
    },
  },
  // No name and no version in package.json: the lockfile takes its name
  // from the directory, and the root entry carries neither.
  noname: {
    pkg: { private: true, dependencies: { ms: '2.1.3' } },
  },
  // A root entry with more than dependency maps in it.
  rootmeta: {
    pkg: {
      name: '@fixture/rootmeta',
      version: '3.1.4',
      license: 'Apache-2.0',
      bin: { rootmeta: 'cli.js' },
      engines: { node: '>= 4.11', npm: '>=6' },
      os: ['!aix'],
      dependencies: { ms: '2.1.3' },
      devDependencies: { semver: '^7.5.0' },
      peerDependencies: { react: '>=16' },
      peerDependenciesMeta: { react: { optional: true } },
    },
  },
  // A `file:` directory dependency: a `link: true` entry plus a key that is
  // not under node_modules.
  link: {
    pkg: {
      name: 'fixture-link',
      version: '1.0.0',
      dependencies: { local: 'file:local', ms: '2.1.3' },
    },
    extra: {
      'local/package.json': styled({ name: 'local', version: '0.0.1', dependencies: { ms: '2.0.0' } }),
    },
  },
  // Style variants: npm copies indent and newline from package.json.
  'style-tab': {
    style: { indent: '\t' },
    pkg: { name: 'fixture-style-tab', version: '1.0.0', dependencies: { ms: '2.1.3', semver: '^7.5.0' } },
  },
  'style-4space': {
    style: { indent: 4 },
    pkg: { name: 'fixture-style-4space', version: '1.0.0', dependencies: { ms: '2.1.3', semver: '^7.5.0' } },
  },
  'style-3space': {
    style: { indent: 3 },
    pkg: { name: 'fixture-style-3space', version: '1.0.0', dependencies: { ms: '2.1.3' } },
  },
  'style-crlf': {
    style: { eol: '\r\n' },
    pkg: { name: 'fixture-style-crlf', version: '1.0.0', dependencies: { ms: '2.1.3', semver: '^7.5.0' } },
  },
  'style-crlf-tab': {
    style: { indent: '\t', eol: '\r\n' },
    pkg: { name: 'fixture-style-crlf-tab', version: '1.0.0', dependencies: { ms: '2.1.3' } },
  },
};

for (const [name, c] of Object.entries(lockCases)) {
  const dir = freshDir('lock', name);
  fs.writeFileSync(path.join(dir, 'package.json'), styled(c.pkg, c.style));
  for (const [rel, text] of Object.entries(c.extra ?? {})) {
    fs.mkdirSync(path.dirname(path.join(dir, rel)), { recursive: true });
    fs.writeFileSync(path.join(dir, rel), text);
  }
  npm(dir, ['install']);
  const out = outDir('lock', name);
  fs.copyFileSync(path.join(dir, 'package.json'), path.join(out, 'package.json'));
  fs.copyFileSync(path.join(dir, 'package-lock.json'), path.join(out, 'package-lock.json'));
  manifest.lock[name] = 'npm install';
  console.log(`lock/${name}`);
}

// ── Manifest edit pairs ─────────────────────────────────────────────────

// Keys after the dependency maps, so a pair shows WHERE npm puts a section
// it has to create.
const tail = { scripts: { test: 'node test.js' }, license: 'MIT' };

const editCases = {
  'add-first': {
    pkg: { name: 'fixture-add-first', version: '1.0.0', ...tail },
    cmd: ['install', 'ms@2.1.3'],
  },
  'add-sorted': {
    pkg: {
      name: 'fixture-add-sorted',
      version: '1.0.0',
      dependencies: { semver: '^7.5.0', 'is-number': '^7.0.0' },
      ...tail,
    },
    cmd: ['install', 'ms@2.1.3', 'JSONStream@1.3.5', 'jsonparse@1.3.1'],
  },
  replace: {
    pkg: { name: 'fixture-replace', version: '1.0.0', dependencies: { ms: '^2.0.0', semver: '^7.5.0' }, ...tail },
    cmd: ['install', 'ms@2.1.2', '--save-exact'],
  },
  'save-dev': {
    pkg: { name: 'fixture-save-dev', version: '1.0.0', dependencies: { ms: '2.1.3' }, ...tail },
    cmd: ['install', '--save-dev', 'left-pad@1.3.0'],
  },
  'save-optional': {
    pkg: { name: 'fixture-save-optional', version: '1.0.0', dependencies: { ms: '2.1.3' }, ...tail },
    cmd: ['install', '--save-optional', 'fsevents@2.3.3'],
  },
  'save-peer': {
    pkg: { name: 'fixture-save-peer', version: '1.0.0', dependencies: { ms: '2.1.3' }, ...tail },
    cmd: ['install', '--save-peer', 'is-number@7.0.0'],
  },
  'move-to-dev': {
    pkg: {
      name: 'fixture-move-to-dev',
      version: '1.0.0',
      dependencies: { ms: '2.1.3', semver: '^7.5.0' },
      devDependencies: { 'is-number': '^7.0.0' },
      ...tail,
    },
    cmd: ['install', '--save-dev', 'ms@2.1.3'],
  },
  'move-last-to-dev': {
    pkg: { name: 'fixture-move-last-to-dev', version: '1.0.0', dependencies: { ms: '2.1.3' }, ...tail },
    cmd: ['install', '--save-dev', 'ms@2.1.3'],
  },
  'move-to-prod': {
    pkg: {
      name: 'fixture-move-to-prod',
      version: '1.0.0',
      devDependencies: { ms: '2.1.3', semver: '^7.5.0' },
      ...tail,
    },
    cmd: ['install', '--save-prod', 'ms@2.1.3'],
  },
  'add-intkeys': {
    pkg: { name: 'fixture-add-intkeys', version: '1.0.0', dependencies: { ms: '2.1.3', 100: '0.0.1' }, ...tail },
    cmd: ['install', '10@0.0.1', '7@0.0.1', '--save-exact'],
  },
  uninstall: {
    pkg: {
      name: 'fixture-uninstall',
      version: '1.0.0',
      dependencies: { debug: '2.6.9', ms: '2.1.3', semver: '^7.5.0' },
      ...tail,
    },
    cmd: ['uninstall', 'debug'],
  },
  'uninstall-last': {
    pkg: {
      name: 'fixture-uninstall-last',
      version: '1.0.0',
      dependencies: { ms: '2.1.3' },
      devDependencies: { semver: '^7.5.0' },
      ...tail,
    },
    cmd: ['uninstall', 'ms'],
  },
  'style-tab': {
    style: { indent: '\t' },
    pkg: { name: 'fixture-edit-tab', version: '1.0.0', dependencies: { semver: '^7.5.0' }, ...tail },
    cmd: ['install', 'ms@2.1.3'],
  },
  'style-4space': {
    style: { indent: 4 },
    pkg: { name: 'fixture-edit-4space', version: '1.0.0', dependencies: { semver: '^7.5.0' }, ...tail },
    cmd: ['install', 'ms@2.1.3'],
  },
  'style-crlf': {
    style: { eol: '\r\n' },
    pkg: { name: 'fixture-edit-crlf', version: '1.0.0', dependencies: { semver: '^7.5.0' }, ...tail },
    cmd: ['install', 'ms@2.1.3'],
  },
};

for (const [name, c] of Object.entries(editCases)) {
  const dir = freshDir('edit', name);
  const pj = path.join(dir, 'package.json');
  const lock = path.join(dir, 'package-lock.json');
  const before = styled(c.pkg, c.style);
  fs.writeFileSync(pj, before);
  npm(dir, ['install']);
  if (fs.readFileSync(pj, 'utf8') !== before) {
    throw new Error(`edit/${name}: a plain install rewrote package.json`);
  }
  const out = outDir('edit', name);
  fs.copyFileSync(pj, path.join(out, 'before.json'));
  fs.copyFileSync(lock, path.join(out, 'before.lock.json'));
  npm(dir, c.cmd);
  fs.copyFileSync(pj, path.join(out, 'after.json'));
  fs.copyFileSync(lock, path.join(out, 'after.lock.json'));
  manifest.edit[name] = `npm ${c.cmd.join(' ')}`;
  console.log(`edit/${name}`);
}

// ── Collation oracle ────────────────────────────────────────────────────
//
// npm orders keys with `localeCompare(b, 'en')`. This writes what that
// comparison says about printable ASCII, so the owned comparison in
// src/collate.rs is checked against the real thing without ICU at test time.

{
  const collator = new Intl.Collator('en');
  const printable = [];
  for (let c = 0x20; c <= 0x7e; c++) printable.push(String.fromCharCode(c));

  // Deterministic PRNG (mulberry32): the corpus must not change run to run.
  let state = 0x6f616d21;
  const rand = () => {
    state = (state + 0x6d2b79f5) | 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  const pick = (alphabet) => alphabet[Math.floor(rand() * alphabet.length)];

  // A small alphabet makes shared prefixes and case-only differences common;
  // the full one covers every printable character in context.
  const small = ['a', 'A', 'b', 'B', 'z', 'Z', '0', '1', '9', '-', '_', '.', '/', '@', '~'];
  const strings = new Set(printable);
  for (const a of printable) for (const b of ['a', 'A', '-', '0']) strings.add(a + b).add(b + a);
  // Every 2- and 3-letter mix of two letters in both cases: the case of an
  // EARLIER letter must lose to a base-letter difference LATER in the string.
  const cased = ['a', 'A', 'b', 'B'];
  for (const x of cased) for (const y of cased) {
    strings.add(x + y);
    for (const z of cased) strings.add(x + y + z);
  }
  while (strings.size < 2400) {
    const alphabet = rand() < 0.7 ? small : printable;
    const len = 1 + Math.floor(rand() * 7);
    let s = '';
    for (let i = 0; i < len; i++) s += pick(alphabet);
    strings.add(s);
  }
  const sorted = [...strings].sort(collator.compare);
  for (let i = 1; i < sorted.length; i++) {
    if (collator.compare(sorted[i - 1], sorted[i]) >= 0) {
      throw new Error(`collation: ${JSON.stringify(sorted[i - 1])} does not sort strictly before ${JSON.stringify(sorted[i])}`);
    }
  }
  const dir = path.join(here, 'collation');
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(
    path.join(dir, 'en.json'),
    JSON.stringify({ locale: 'en', characters: printable.sort(collator.compare), sorted }, null, 1) + '\n',
  );
  console.log('collation/en.json');
}

fs.writeFileSync(path.join(here, 'MANIFEST.json'), JSON.stringify(manifest, null, 2) + '\n');
fs.rmSync(scratch, { recursive: true, force: true });
console.log('done');
