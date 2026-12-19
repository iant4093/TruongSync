#!/usr/bin/env node
// Before publishing: checks every updater archive's .sig against the app's updater public key,
// so a release signed with the wrong key (which installed copies would refuse) never goes out.
// Usage: node .github/scripts/verify-updater-sigs.mjs <tauri.conf.json> <assets dir>
// The key is UPDATER_PUBKEY when set, otherwise plugins.updater.pubkey in tauri.conf.json.
import { readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
import { verifyArtifactSignature } from './verify-minisign.mjs';

const [confPath, dir] = process.argv.slice(2);
const conf = JSON.parse(readFileSync(confPath, 'utf8'));
const pubkey = (process.env.UPDATER_PUBKEY || '').trim() || conf?.plugins?.updater?.pubkey;
if (!pubkey) {
  console.error('::error::No updater public key (plugins.updater.pubkey or UPDATER_PUBKEY)');
  process.exit(1);
}
const sigs = readdirSync(dir).filter((f) => f.endsWith('.sig'));
if (sigs.length < 2) {
  console.error(`::error::Expected updater signatures for macOS and Windows, found ${sigs.length}`);
  process.exit(1);
}
for (const sig of sigs) {
  const file = sig.slice(0, -4);
  await verifyArtifactSignature(join(dir, file), readFileSync(join(dir, sig), 'utf8').trim(), pubkey);
  console.log(`Signature matches the app's update key: ${file}`);
}
