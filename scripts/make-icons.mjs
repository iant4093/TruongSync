#!/usr/bin/env node
// Makes every icon a desktop app needs from one drawing (an SVG made from app-icon-base.svg,
// with the app's white glyph inside `<g id="glyph">`). Run from the app's folder:
//
//   node scripts/make-icons.mjs icon.svg
//
// Writes:
//   src-tauri/icons/*            Mac .icns, Windows .ico and the PNG sizes Tauri bundles
//   src-tauri/icons/tray-icon.png the glyph alone, 44×44, for the menu bar / tray (Mac draws it
//                                 as a template, so it follows a light or dark menu bar)
//   public/app-icon.png           512×512, for the sidebar, the mini view and the README
//   src-tauri/installer/*.bmp     the Windows installer art (needs Python 3 with Pillow;
//                                 skipped with a note otherwise)
//
// Uses the app's own Tauri CLI (`npx tauri icon`), which reads SVG directly.
import { spawnSync } from 'node:child_process';
import {
  copyFileSync,
  existsSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const root = process.cwd();
const svgArg = process.argv[2];
if (!svgArg) {
  console.error('Usage: node scripts/make-icons.mjs <icon.svg>');
  process.exit(1);
}
const svgPath = resolve(root, svgArg);
const svg = readFileSync(svgPath, 'utf8');
const tauriDir = join(root, 'src-tauri');
if (!existsSync(join(tauriDir, 'tauri.conf.json'))) {
  console.error('Run this from the app folder (the one with src-tauri/tauri.conf.json).');
  process.exit(1);
}

const npx = process.platform === 'win32' ? 'npx.cmd' : 'npx';
function tauriIcon(input, args) {
  const run = spawnSync(npx, ['tauri', 'icon', input, ...args], {
    cwd: root,
    stdio: 'inherit',
    shell: process.platform === 'win32',
  });
  if (run.status !== 0) process.exit(run.status ?? 1);
}

/** The `<g id="glyph">…</g>` group, cut out on a transparent square around its optical box. */
function glyphOnly(source) {
  const start = source.search(/<g[^>]*id="glyph"/);
  if (start < 0) {
    console.error('The SVG has no <g id="glyph"> group (start from branding/app-icon-base.svg).');
    process.exit(1);
  }
  // The matching </g>, counting nested groups.
  let depth = 0;
  let end = -1;
  const tag = /<\/?g\b[^>]*>/g;
  tag.lastIndex = start;
  for (let m = tag.exec(source); m; m = tag.exec(source)) {
    if (m[0].startsWith('</')) depth -= 1;
    else if (!m[0].endsWith('/>')) depth += 1;
    if (depth === 0) {
      end = m.index + m[0].length;
      break;
    }
  }
  const defs = source.match(/<defs[\s\S]*?<\/defs>/)?.[0] ?? '';
  // The glyph's optical box is 252..772; a little margin keeps strokes from touching the edge.
  return `<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024" viewBox="232 232 560 560" fill="none">${defs}${source.slice(start, end)}</svg>`;
}

const tmp = mkdtempSync(join(tmpdir(), 'truong-icons-'));
try {
  // 1. Every bundle icon (icon.icns, icon.ico, 32x32, 128x128, 128x128@2x, icon.png). Tauri also
  //    makes phone and Windows Store sizes; desktop apps don't ship them.
  const iconsDir = join(tauriDir, 'icons');
  tauriIcon(svgPath, ['-o', iconsDir]);
  for (const extra of readdirSync(iconsDir)) {
    if (/^(android|ios)$|^Square\d+x\d+Logo\.png$|^StoreLogo\.png$|^64x64\.png$/.test(extra)) {
      rmSync(join(iconsDir, extra), { recursive: true, force: true });
    }
  }

  // 2. The sidebar / README icon.
  tauriIcon(svgPath, ['-o', tmp, '-p', '512']);
  copyFileSync(join(tmp, '512x512.png'), join(root, 'public', 'app-icon.png'));

  // 3. The menu bar / tray icon: the glyph alone.
  const glyphSvg = join(tmp, 'glyph.svg');
  writeFileSync(glyphSvg, glyphOnly(svg));
  tauriIcon(glyphSvg, ['-o', tmp, '-p', '44']);
  copyFileSync(join(tmp, '44x44.png'), join(tauriDir, 'icons', 'tray-icon.png'));

  // 4. Windows installer art from the new icon.
  const art = join(here, 'make-installer-art.py');
  const py = process.platform === 'win32' ? 'python' : 'python3';
  const drawn = existsSync(art)
    ? spawnSync(py, [art, tauriDir], { stdio: 'inherit' })
    : { status: 1 };
  if (drawn.status !== 0) {
    console.warn(
      'Installer art not redrawn (needs Python 3 with Pillow: pip install pillow). Run scripts/make-installer-art.py later.',
    );
  }
  console.log(
    'Icons written. Commit src-tauri/icons, public/app-icon.png and src-tauri/installer.',
  );
} finally {
  rmSync(tmp, { recursive: true, force: true });
}
