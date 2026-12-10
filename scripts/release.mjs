#!/usr/bin/env node
// scripts/release.mjs
// One-command release build:
//   1. stages self-contained rclone + ExifTool sidecars
//   2. builds with Tauri, signing the updater archive with your private key
//   3. writes latest.json (the manifest the in-app updater reads)
//
// Usage: npm run app:build [-- --notes "What changed"] [-- <extra tauri build args>]
// Signing key: $TAURI_SIGNING_PRIVATE_KEY, or ~/.tauri/truongsync.key (created by `tauri signer generate`).

import { spawnSync } from 'node:child_process';
import { existsSync, readdirSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const args = process.argv.slice(2);

function extractFlag(argv, longName, shortName, removeFromArgv = false) {
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === longName || (shortName && a === shortName)) {
      const val = argv[i + 1] ?? '';
      if (removeFromArgv) argv.splice(i, 2);
      return val;
    }
    if (a.startsWith(`${longName}=`)) {
      const val = a.slice(longName.length + 1);
      if (removeFromArgv) argv.splice(i, 1);
      return val;
    }
  }
  return null;
}

const notes = extractFlag(args, '--notes', null, true) ?? '';

const conf = JSON.parse(readFileSync(join(root, 'src-tauri', 'tauri.conf.json'), 'utf8'));
const cfgRaw = extractFlag(args, '--config', '-c', false);
let override = {};
if (cfgRaw) {
  const cfgArg = cfgRaw.trim();
  if (cfgArg.startsWith('{')) {
    override = JSON.parse(cfgArg);
  } else if (existsSync(resolve(root, cfgArg))) {
    override = JSON.parse(readFileSync(resolve(root, cfgArg), 'utf8'));
  }
}
const version = override.version ?? conf.version;
const endpoint = override.plugins?.updater?.endpoints?.[0] ?? conf.plugins?.updater?.endpoints?.[0] ?? '';

const targetTriple = extractFlag(args, '--target', '-t', false);

// 1a. Fetch bundled rclone + ExifTool sidecars BEFORE loading the release signing private key
const sidecarEnv = { ...process.env };
delete sidecarEnv.TAURI_SIGNING_PRIVATE_KEY;
delete sidecarEnv.TAURI_SIGNING_PRIVATE_KEY_PATH;
delete sidecarEnv.TAURI_SIGNING_PRIVATE_KEY_PASSWORD;
const sidecarArgs = [join(root, 'scripts', 'fetch-sidecars.mjs')];
if (targetTriple) {
  sidecarArgs.push('--target', targetTriple);
}
const fetchSidecars = spawnSync(process.execPath, sidecarArgs, {
  cwd: root,
  env: sidecarEnv,
  stdio: 'inherit',
});
if (fetchSidecars.status !== 0) process.exit(fetchSidecars.status ?? 1);

// 1b. Signing key for updater artifacts (respects either TAURI_SIGNING_PRIVATE_KEY or TAURI_SIGNING_PRIVATE_KEY_PATH)
const env = { ...process.env };
env.TS_BUILD_VERSION ??= version;
if (!env.TAURI_SIGNING_PRIVATE_KEY && !env.TAURI_SIGNING_PRIVATE_KEY_PATH) {
  const keyFile = join(homedir(), '.tauri', 'truongsync.key');
  if (!existsSync(keyFile)) {
    console.error('[release] No signing key. Run: npx tauri signer generate -w ~/.tauri/truongsync.key');
    process.exit(1);
  }
  env.TAURI_SIGNING_PRIVATE_KEY = readFileSync(keyFile, 'utf8');
}
env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD ??= '';

// Run the local Tauri CLI through Node: `npx` is `npx.cmd` on Windows, which spawnSync cannot
// start without a shell.
const tauriCli = join(root, 'node_modules', '@tauri-apps', 'cli', 'tauri.js');
// Record build start: only artifacts produced by THIS build may be picked
// (a stale .sig from a previous/interrupted build must never publish).
const buildStartMs = Date.now();
const build = spawnSync(process.execPath, [tauriCli, 'build', ...args], { cwd: root, env, stdio: 'inherit' });
if (build.status !== 0) process.exit(build.status ?? 1);

// 2. latest.json — upload it plus the .tar.gz/.exe next to it to the GitHub release v<version>.
const bundleCandidates = targetTriple
  ? [
      join(root, 'target', targetTriple, 'release', 'bundle'),
      join(root, 'src-tauri', 'target', targetTriple, 'release', 'bundle'),
    ]
  : [
      join(root, 'target', 'release', 'bundle'),
      join(root, 'src-tauri', 'target', 'release', 'bundle'),
    ];
const bundleDir = bundleCandidates.find((dir) => existsSync(dir)) ?? bundleCandidates[0];
const platformKey = targetTriple
  ? `${targetTriple.includes('apple-darwin') ? 'darwin' : targetTriple.includes('windows') ? 'windows' : 'linux'}-${
      targetTriple.startsWith('aarch64') ? 'aarch64' : 'x86_64'
    }`
  : `${process.platform === 'darwin' ? 'darwin' : process.platform === 'win32' ? 'windows' : 'linux'}-${
      process.arch === 'arm64' ? 'aarch64' : 'x86_64'
    }`;
const downloadBase = endpoint.includes('/releases/latest/download/')
  ? endpoint.replace(/\/releases\/latest\/download\/.*$/, `/releases/download/v${version}/`)
  : '';

const archives = [];
for (const sub of ['macos', 'nsis', 'msi', 'appimage']) {
  const dir = join(bundleDir, sub);
  if (!existsSync(dir)) continue;
  for (const f of readdirSync(dir)) {
    if (f.endsWith('.sig')) {
      const sigPath = join(dir, f);
      archives.push({
        file: f.slice(0, -4),
        dir,
        sig: readFileSync(sigPath, 'utf8').trim(),
        mtimeMs: statSync(sigPath).mtimeMs,
      });
    }
  }
}
if (!archives.length) {
  console.error('[release] No signed updater archives found (is createUpdaterArtifacts enabled?) — failing the release build.');
  process.exit(1);
}
// Freshness gate: discard artifacts older than this build's start (stale
// leftovers from previous builds, e.g. when this run produced no updater
// artifact). Small skew allowance for clock granularity.
const freshArchives = archives.filter((a) => a.mtimeMs >= buildStartMs - 5000);
if (!freshArchives.length) {
  console.error('[release] No updater artifacts produced by THIS build (only stale ones exist) — failing instead of publishing a stale signature.');
  process.exit(1);
}
archives.length = 0;
archives.push(...freshArchives);
// Prefer newest archive matching the built version (NSIS on Windows, never MSI).
archives.sort((a, b) => b.mtimeMs - a.mtimeMs);
const nsisArchives = archives.filter((a) => a.dir.endsWith('nsis'));
const pool = nsisArchives.length ? nsisArchives : archives;
const pick = pool.find((a) => a.file.includes(version)) ?? pool[0];
const manifest = {
  version,
  notes: notes || `TruongSync ${version}`,
  pub_date: new Date().toISOString(),
  platforms: {
    [platformKey]: { signature: pick.sig, url: `${downloadBase}${encodeURIComponent(pick.file)}` },
  },
};
const out = join(bundleDir, 'latest.json');
writeFileSync(out, JSON.stringify(manifest, null, 2) + '\n');
console.log(`\n[release] ${pick.file} (+ .sig) and latest.json are in ${bundleDir}`);
console.log(`[release] Upload both to the GitHub release "v${version}".`);
