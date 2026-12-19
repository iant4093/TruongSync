#!/usr/bin/env node
// scripts/verify-minisign.mjs
// Cryptographically verifies Tauri updater minisign (.sig) files against
// plugins.updater.pubkey in src-tauri/tauri.conf.json using Node's built-in Ed25519 + BLAKE2b-512.

import { createHash, createPublicKey, verify as cryptoVerify } from 'node:crypto';
import { createReadStream, readFileSync } from 'node:fs';
import { pipeline } from 'node:stream/promises';
import { fileURLToPath } from 'node:url';

const ED25519_SPKI_PREFIX = Buffer.from('302a300506032b6570032100', 'hex');

function decodeMinisignBlock(rawText, expectedLines) {
  const trimmed = rawText.replace(/^\uFEFF/, '').trim();
  const directLines = trimmed.split(/\r?\n/).filter((l) => l.length > 0);
  if (directLines.length >= expectedLines && directLines[0].startsWith('untrusted comment:')) {
    return directLines;
  }
  const decoded = Buffer.from(trimmed, 'base64').toString('utf8').trim();
  const decodedLines = decoded.split(/\r?\n/).filter((l) => l.length > 0);
  if (decodedLines.length >= expectedLines && decodedLines[0].startsWith('untrusted comment:')) {
    return decodedLines;
  }
  throw new Error(`Invalid minisign block (expected ${expectedLines} lines)`);
}

export function parseMinisignPubkey(pubkeyStr) {
  const lines = decodeMinisignBlock(pubkeyStr, 2);
  const raw = Buffer.from(lines[1].trim(), 'base64');
  if (raw.length !== 42 || raw.subarray(0, 2).toString('ascii') !== 'Ed') {
    throw new Error('Invalid minisign public key payload');
  }
  const keyId = raw.subarray(2, 10);
  const pubBytes = raw.subarray(10, 42);
  const publicKey = createPublicKey({
    key: Buffer.concat([ED25519_SPKI_PREFIX, pubBytes]),
    format: 'der',
    type: 'spki',
  });
  return { keyId, publicKey };
}

export async function verifyArtifactSignature(artifactPath, signatureText, pubkeyStr) {
  const { keyId: expectedKeyId, publicKey } = parseMinisignPubkey(pubkeyStr);
  const lines = decodeMinisignBlock(signatureText, 4);
  const sigBlock = Buffer.from(lines[1].trim(), 'base64');
  if (sigBlock.length !== 74) {
    throw new Error(`Invalid minisign signature block length: ${sigBlock.length}`);
  }
  const alg = sigBlock.subarray(0, 2).toString('ascii');
  if (alg !== 'ED' && alg !== 'Ed') {
    throw new Error(`Unsupported minisign signature algorithm: ${alg}`);
  }
  const sigKeyId = sigBlock.subarray(2, 10);
  if (!sigKeyId.equals(expectedKeyId)) {
    throw new Error(
      `Minisign key ID mismatch: signature uses ${sigKeyId.toString('hex')}, tauri.conf.json expects ${expectedKeyId.toString('hex')}`,
    );
  }
  const sigBytes = sigBlock.subarray(10, 74);

  let payload;
  if (alg === 'ED') {
    const hash = createHash('blake2b512');
    await pipeline(createReadStream(artifactPath), hash);
    payload = hash.digest();
  } else {
    payload = readFileSync(artifactPath);
  }

  if (!cryptoVerify(null, payload, publicKey, sigBytes)) {
    throw new Error(`Ed25519 artifact signature verification failed for ${artifactPath}`);
  }

  const TRUSTED_COMMENT_PREFIX = 'trusted comment: ';
  if (!lines[2].startsWith(TRUSTED_COMMENT_PREFIX)) {
    throw new Error('Missing trusted comment line in minisign signature');
  }
  const trustedComment = lines[2].slice(TRUSTED_COMMENT_PREFIX.length);
  const globalSig = Buffer.from(lines[3].trim(), 'base64');
  if (globalSig.length !== 64) {
    throw new Error(`Invalid global signature length: ${globalSig.length}`);
  }
  const globalMsg = Buffer.concat([sigBytes, Buffer.from(trustedComment, 'utf8')]);
  if (!cryptoVerify(null, globalMsg, publicKey, globalSig)) {
    throw new Error(`Ed25519 global trusted-comment signature verification failed for ${artifactPath}`);
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const [artifactPath, sigPath, confPath] = process.argv.slice(2);
  if (!artifactPath || !sigPath || !confPath) {
    console.error('Usage: node scripts/verify-minisign.mjs <artifact> <sig-file> <tauri.conf.json>');
    process.exit(2);
  }
  const conf = JSON.parse(readFileSync(confPath, 'utf8'));
  const pubkey = conf?.plugins?.updater?.pubkey;
  if (!pubkey) {
    console.error('Missing plugins.updater.pubkey in tauri.conf.json');
    process.exit(1);
  }
  const sigText = readFileSync(sigPath, 'utf8').trim();
  await verifyArtifactSignature(artifactPath, sigText, pubkey);
  console.log(`[minisign] Verified signature for ${artifactPath}`);
}
