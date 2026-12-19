#!/usr/bin/env node
// CI check of the one-time move into the shared folder layout, run after the launch check.
// Puts the app's files back where versions before 1.0.x kept them (state.db and rclone.conf
// straight in TruongSync in the roaming data folder), starts the app, and checks that they
// moved into data/, that the old copies are kept in backups/before-move unchanged, and that a
// second start moves nothing again.
//
// Usage: node .github/scripts/old-layout-check.mjs <path/to/tauri.conf.json> <bundle dir>
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  existsSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  renameSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';

const [confPath, bundleDir] = process.argv.slice(2);
const conf = JSON.parse(readFileSync(confPath, 'utf8'));
const product = conf.productName;
const fail = (msg) => {
  console.error(`::error::${msg}`);
  process.exit(1);
};

let exe, home, old;
if (process.platform === 'darwin') {
  const app = join(bundleDir, 'macos', `${product}.app`);
  const plist = spawnSync('plutil', ['-extract', 'CFBundleExecutable', 'raw', join(app, 'Contents', 'Info.plist')], { encoding: 'utf8' });
  exe = join(app, 'Contents', 'MacOS', plist.stdout.trim());
  home = join(homedir(), 'Library', 'Application Support', product);
  old = home;
} else if (process.platform === 'win32') {
  home = join(process.env.LOCALAPPDATA, product);
  old = join(process.env.APPDATA, product);
  // Found the same way as the launch check (smoke-installer.mjs).
  const exes = readdirSync(home).filter((f) => f.toLowerCase().endsWith('.exe') && !/^uninstall/i.test(f));
  exe = conf.mainBinaryName
    ? `${conf.mainBinaryName}.exe`
    : exes.find((f) => f.toLowerCase() === `${product.toLowerCase()}.exe`) || exes[0];
  if (!exe) fail(`No app executable in ${home}`);
  exe = join(home, exe);
} else {
  fail(`Unsupported platform ${process.platform}`);
}

async function runFor(seconds) {
  const child = spawn(exe, [], { stdio: 'ignore', detached: process.platform !== 'win32' });
  let exited = null;
  child.on('exit', (code) => { exited = code; });
  await new Promise((r) => setTimeout(r, seconds * 1000));
  if (exited !== null) fail(`App exited during the move check (code ${exited})`);
  if (process.platform === 'win32') spawnSync('taskkill', ['/PID', String(child.pid), '/T', '/F'], { stdio: 'ignore' });
  else { try { process.kill(-child.pid, 'SIGKILL'); } catch { child.kill('SIGKILL'); } }
  await new Promise((r) => setTimeout(r, 2000));
}

const sha = (path) => createHash('sha256').update(readFileSync(path)).digest('hex');
const data = join(home, 'data');
const backups = join(home, 'backups', 'before-move');

// The launch check started the app on a fresh folder; its database becomes the "old" one.
if (!existsSync(join(data, 'state.db'))) fail(`The first start made no ${join(data, 'state.db')}`);
mkdirSync(old, { recursive: true });
for (const f of readdirSync(data)) {
  if (f.startsWith('state.db')) renameSync(join(data, f), join(old, f));
}
const conf1 = '[ci-local]\ntype = local\n';
writeFileSync(join(old, 'rclone.conf'), conf1);
mkdirSync(join(old, 'logs'), { recursive: true });
rmSync(join(home, 'layout.json'), { force: true });
rmSync(data, { recursive: true, force: true });
rmSync(join(home, 'backups'), { recursive: true, force: true });
const oldDbHash = sha(join(old, 'state.db'));
console.log(`Old layout set up in ${old}`);

await runFor(20);

if (!existsSync(join(home, 'layout.json'))) fail('The move did not finish: no layout.json');
if (!existsSync(join(data, 'state.db'))) fail('state.db did not move into data/');
if (readFileSync(join(data, 'rclone.conf'), 'utf8') !== conf1) fail('rclone.conf did not move as it was');
if (existsSync(join(old, 'state.db'))) fail('The old state.db is still in use');
const kept = readdirSync(backups, { recursive: true }).filter((f) => String(f).endsWith('state.db'));
if (kept.length !== 1) fail(`Expected one kept copy of state.db, found ${kept.length}`);
if (sha(join(backups, String(kept[0]))) !== oldDbHash) fail('The kept copy of state.db changed');
if (process.platform === 'win32' && existsSync(old)) fail(`The empty old folder ${old} is still there`);
console.log('Moved into data/, old copies kept unchanged');

const layoutBefore = readFileSync(join(home, 'layout.json'), 'utf8');
const backupsBefore = readdirSync(backups).length;
await runFor(10);
if (readFileSync(join(home, 'layout.json'), 'utf8') !== layoutBefore) fail('A second start moved again');
if (readdirSync(backups).length !== backupsBefore) fail('A second start made new backups');
console.log('A second start left everything as it was');
