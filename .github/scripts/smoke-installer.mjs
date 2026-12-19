#!/usr/bin/env node
// CI launch check for a freshly built desktop installer.
// macOS: checks the built .app; Windows: silently installs the NSIS setup.
// Then confirms every bundled helper and resource folder from tauri.conf.json is present,
// starts the app and fails if it exits within the first seconds.
//
// Usage: node .github/scripts/smoke-installer.mjs <path/to/tauri.conf.json> <bundle dir>
import { spawn, spawnSync } from 'node:child_process';
import { existsSync, openSync, readFileSync, readdirSync, statSync } from 'node:fs';
import { basename, join } from 'node:path';

const [confPath, bundleDir] = process.argv.slice(2);
if (!confPath || !bundleDir) {
  console.error('usage: smoke-installer.mjs <tauri.conf.json> <bundle dir>');
  process.exit(2);
}
const conf = JSON.parse(readFileSync(confPath, 'utf8'));
const product = conf.productName;
const SETTLE_SECONDS = Number(process.env.SMOKE_SECONDS || 20);
const fail = (msg) => { console.error(`::error::${msg}`); process.exit(1); };

let exe, resourceRoot, binDir;
if (process.platform === 'darwin') {
  const app = join(bundleDir, 'macos', `${product}.app`);
  if (!existsSync(app)) fail(`Missing app bundle ${app}`);
  const plist = spawnSync('plutil', ['-extract', 'CFBundleExecutable', 'raw', join(app, 'Contents', 'Info.plist')], { encoding: 'utf8' });
  exe = join(app, 'Contents', 'MacOS', plist.stdout.trim());
  resourceRoot = join(app, 'Contents', 'Resources');
  binDir = join(app, 'Contents', 'MacOS');
} else if (process.platform === 'win32') {
  const setups = readdirSync(join(bundleDir, 'nsis')).filter((f) => f.endsWith('-setup.exe'));
  if (setups.length !== 1) fail(`Expected 1 NSIS installer, found ${setups.length}`);
  const setup = join(bundleDir, 'nsis', setups[0]);
  console.log(`Installing ${setup} silently`);
  const res = spawnSync(setup, ['/S'], { stdio: 'inherit' });
  if (res.status !== 0) fail(`Installer exited with ${res.status}`);
  const candidates = [
    join(process.env.LOCALAPPDATA || '', product),
    join(process.env.ProgramFiles || 'C:\\Program Files', product),
  ];
  const dir = candidates.find((d) => existsSync(d));
  if (!dir) fail(`Install folder not found (looked in ${candidates.join(', ')})`);
  const exes = readdirSync(dir).filter((f) => f.toLowerCase().endsWith('.exe') && !/^uninstall/i.test(f));
  const main = conf.mainBinaryName ? `${conf.mainBinaryName}.exe` : exes.find((f) => f.toLowerCase() === `${product.toLowerCase()}.exe`) || exes[0];
  if (!main) fail(`No app executable in ${dir}`);
  exe = join(dir, main);
  resourceRoot = dir;
  binDir = dir;
} else {
  fail(`Unsupported platform ${process.platform}`);
}
console.log(`App executable: ${exe}`);
if (!existsSync(exe)) fail(`Missing app executable ${exe}`);

// Bundled helpers (externalBin) sit next to the main executable.
const missing = [];
for (const bin of conf.bundle?.externalBin ?? []) {
  const name = basename(bin) + (process.platform === 'win32' ? '.exe' : '');
  if (!existsSync(join(binDir, name))) missing.push(name);
}
// Resource folders and files from bundle.resources (map or list form).
const resources = conf.bundle?.resources;
const targets = Array.isArray(resources)
  ? resources.map((src) => src.replace(/\/?\*.*$/, ''))
  : Object.entries(resources ?? {}).map(([src, target]) => (target && target !== '.' ? target : src.replace(/\/?\*.*$/, '')));
for (const t of targets) {
  const rel = t.replace(/\/+$/, '');
  if (!rel) continue;
  const p = join(resourceRoot, ...rel.split('/'));
  if (!existsSync(p)) { missing.push(rel); continue; }
  if (statSync(p).isDirectory() && readdirSync(p).length === 0) missing.push(`${rel} (empty)`);
}
if (missing.length) fail(`Installed app is missing bundled files: ${missing.join(', ')}`);
console.log(`Bundled helpers and resources present (${targets.length + (conf.bundle?.externalBin?.length ?? 0)} checked)`);

// Launch and make sure it stays up.
const logPath = join(process.env.RUNNER_TEMP || '.', 'smoke-launch.log');
const log = openSync(logPath, 'w');
const child = spawn(exe, [], { stdio: ['ignore', log, log], detached: process.platform !== 'win32' });
let exited = null;
child.on('exit', (code, signal) => { exited = { code, signal }; });
child.on('error', (err) => { exited = { code: -1, signal: String(err) }; });
await new Promise((r) => setTimeout(r, SETTLE_SECONDS * 1000));
const tail = () => { try { console.log(readFileSync(logPath, 'utf8').split('\n').slice(-40).join('\n')); } catch {} };
if (exited) {
  tail();
  fail(`App exited ${SETTLE_SECONDS}s after launch (code ${exited.code}, signal ${exited.signal})`);
}
console.log(`App still running after ${SETTLE_SECONDS}s, stopping it`);
if (process.platform === 'win32') spawnSync('taskkill', ['/PID', String(child.pid), '/T', '/F'], { stdio: 'ignore' });
else { try { process.kill(-child.pid, 'SIGKILL'); } catch { child.kill('SIGKILL'); } }
process.exit(0);
