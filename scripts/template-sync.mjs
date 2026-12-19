#!/usr/bin/env node
// Keeps an app's copies of TruongTemplate files in step with the template.
//
// Each app keeps its own copy of the shared files (so one bad template change can't break every
// app at once) and a `template.lock.json` that records, for every copy, which template file it
// came from, the template commit and a hash of what was written. From the app's folder:
//
//   node scripts/template-sync.mjs check    lists copies edited here and copies the template has
//                                           changed since; CI runs this and shows them as warnings
//   node scripts/template-sync.mjs update   brings in the template's newer versions of copies not
//                                           edited here (edited ones are listed, not touched)
//   node scripts/template-sync.mjs init     records the app's current copies as the starting point
//   node scripts/template-sync.mjs adopt    for an app made before the starter: writes the template's
//                                           current version of every shared file over the app's own,
//                                           then records them; review `git diff` and put back what
//                                           the app really needs (those then show as changed here)
//
// `scripts/create-app.mjs` in the template writes the first lock for a new app. Files are adapted
// the same way every time: placeholders like TruongSync filled in from the lock's `values`, and
// relative imports pointed at where the app keeps each shared file.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, posix, relative } from 'node:path';
import { fileURLToPath } from 'node:url';

export const TEMPLATE_REPO = 'iant4093/TruongTemplate';
export const LOCK_FILE = 'template.lock.json';

/** Template file → where every desktop app keeps it. */
export const FILES = {
  // Backend (src-tauri/src)
  'desktop-shell/about.rs': 'src-tauri/src/about.rs',
  'desktop-shell/command_check.rs': 'src-tauri/src/command_check.rs',
  'desktop-shell/data_home.rs': 'src-tauri/src/data_home.rs',
  'desktop-shell/error_log.rs': 'src-tauri/src/error_log.rs',
  'desktop-shell/main_window.rs': 'src-tauri/src/main_window.rs',
  'desktop-shell/quit.rs': 'src-tauri/src/quit.rs',
  'desktop-shell/settings_file.rs': 'src-tauri/src/settings_file.rs',
  'desktop-shell/tray.rs': 'src-tauri/src/tray.rs',
  'desktop-shell/tray_popover.rs': 'src-tauri/src/tray_popover.rs',
  'updater/tauri/auto_update.rs': 'src-tauri/src/auto_update.rs',
  'updater/tauri/updater.rs': 'src-tauri/src/updater.rs',
  'desktop-shell/installer/installer.nsh': 'src-tauri/installer/installer.nsh',
  // Front end
  'desktop-shell/AboutCard.tsx': 'src/components/AboutCard.tsx',
  'desktop-shell/ContextMenu.tsx': 'src/components/ContextMenu.tsx',
  'desktop-shell/Dropdown.tsx': 'src/components/Dropdown.tsx',
  'desktop-shell/ErrorBoundary.tsx': 'src/components/ErrorBoundary.tsx',
  'desktop-shell/Feedback.tsx': 'src/components/Feedback.tsx',
  'desktop-shell/Sidebar.tsx': 'src/components/Sidebar.tsx',
  'desktop-shell/Skeleton.tsx': 'src/components/Skeleton.tsx',
  'desktop-shell/WindowControls.tsx': 'src/components/WindowControls.tsx',
  'desktop-shell/ui.tsx': 'src/components/ui.tsx',
  'updater/tauri/UpdateNotice.tsx': 'src/components/UpdateNotice.tsx',
  'updater/tauri/UpdateSettingsCard.tsx': 'src/components/UpdateSettingsCard.tsx',
  'updater/tauri/WhatsNewNotice.tsx': 'src/components/WhatsNewNotice.tsx',
  'desktop-shell/appSettings.ts': 'src/lib/appSettings.ts',
  'desktop-shell/appShell.ts': 'src/lib/appShell.ts',
  'desktop-shell/clipboard.ts': 'src/lib/clipboard.ts',
  'desktop-shell/escapeStack.ts': 'src/lib/escapeStack.ts',
  'desktop-shell/format.ts': 'src/lib/format.ts',
  'desktop-shell/lastPage.ts': 'src/lib/lastPage.ts',
  'desktop-shell/motion.ts': 'src/lib/motion.ts',
  'updater/tauri/autoUpdate.ts': 'src/lib/autoUpdate.ts',
  'desktop-shell/feedback.ts': 'src/store/feedback.ts',
  'desktop-shell/blockPrint.ts': 'src/blockPrint.ts',
  'desktop-shell/mini-view/MiniView.tsx': 'src/tray/MiniView.tsx',
  'styling/codex-dark/theme.css': 'src/styles/theme.css',
  'styling/codex-dark/motion.css': 'src/styles/motion.css',
  'styling/themes/themes.ts': 'src/theme/themes.ts',
  'styling/themes/ThemePicker.tsx': 'src/theme/ThemePicker.tsx',
  'desktop-shell/testing/tauriMock.ts': 'tests/tauriMock.ts',
  'desktop-shell/testing/format.test.ts': 'tests/format.test.ts',
  // Tools
  'branding/make-icons.mjs': 'scripts/make-icons.mjs',
  'desktop-shell/installer/make-installer-art.py': 'scripts/make-installer-art.py',
  'scripts/template-sync.mjs': 'scripts/template-sync.mjs',
};

/** Copied once when an app is made, then the app's own (it changes them for itself). */
export const SEED_FILES = {
  // CI files: kept by each app's own pipeline work (and later the shared workflow).
  'ci-cd/tauri-desktop/ci.yml': '.github/workflows/ci.yml',
  'ci-cd/tauri-desktop/rust-toolchain.toml': 'rust-toolchain.toml',
  'ci-cd/tauri-desktop/audit.yml': '.github/workflows/audit.yml',
  'ci-cd/tauri-desktop/dependabot.yml': '.github/dependabot.yml',
  'ci-cd/tauri-desktop/scripts/find-main-build.sh': '.github/scripts/find-main-build.sh',
  'ci-cd/tauri-desktop/scripts/smoke-installer.mjs': '.github/scripts/smoke-installer.mjs',
  'ci-cd/tauri-desktop/scripts/verify-minisign.mjs': '.github/scripts/verify-minisign.mjs',
  'ci-cd/tauri-desktop/scripts/verify-updater-sigs.mjs': '.github/scripts/verify-updater-sigs.mjs',
  'desktop-shell/mini-view/tray.html': 'tray.html',
  'repo-hygiene/gitignore.template': '.gitignore',
  // Its run() lists what this app registers; the helpers above it come from the template.
  'desktop-shell/uninstall.rs': 'src-tauri/src/uninstall.rs',
};

const IMPORT_RE = /((?:from|import)\s+['"])(\.{1,2}\/[^'"]+)(['"])/g;

const stem = (p) => posix.basename(p).replace(/\.(tsx?|css)$/, '');

/** Fills placeholders and points relative imports at where the app keeps each shared file. */
export function adapt(text, templatePath, values, files = FILES) {
  let out = text.replace(/\{\{([A-Z_]+)\}\}/g, (all, key) => values[key] ?? all);
  if (!/\.(tsx?|css)$/.test(templatePath)) return out;
  const appPath = files[templatePath];
  if (!appPath) return out;
  const fromDir = posix.dirname(appPath);
  const targets = Object.values(files).filter((p) => /\.(tsx?|css)$/.test(p));
  out = out.replace(IMPORT_RE, (all, pre, spec, post) => {
    const wanted = stem(spec);
    const keepExt = spec.endsWith('.css');
    const target = targets.find((p) => stem(p) === wanted && p.endsWith('.css') === keepExt);
    if (!target) return all;
    let rel = posix.relative(fromDir, keepExt ? target : target.replace(/\.(tsx?)$/, ''));
    if (!rel.startsWith('.')) rel = `./${rel}`;
    return `${pre}${rel}${post}`;
  });
  return out;
}

export const hash = (text) =>
  createHash('sha256').update(text.replace(/\r\n/g, '\n')).digest('hex');

async function fetchTemplate(path, ref) {
  const url = `https://raw.githubusercontent.com/${TEMPLATE_REPO}/${ref}/${path}`;
  const res = await fetch(url);
  if (res.status === 404) return null;
  if (!res.ok) throw new Error(`${url}: ${res.status}`);
  return res.text();
}

function latestCommit() {
  // git's own protocol needs no API token and isn't rate limited like the REST API.
  const out = execFileSync(
    'git',
    ['ls-remote', `https://github.com/${TEMPLATE_REPO}`, 'refs/heads/main'],
    {
      encoding: 'utf8',
    },
  );
  const sha = out.split(/\s/)[0];
  if (!/^[0-9a-f]{40}$/.test(sha)) throw new Error("Could not read the template's latest commit.");
  return sha;
}

function readLock(root) {
  const path = join(root, LOCK_FILE);
  if (!existsSync(path)) {
    console.error(`No ${LOCK_FILE} here. Run "node scripts/template-sync.mjs init" first.`);
    process.exit(1);
  }
  return JSON.parse(readFileSync(path, 'utf8'));
}

function writeLock(root, lock) {
  writeFileSync(join(root, LOCK_FILE), `${JSON.stringify(lock, null, 2)}\n`);
}

/** `ci` prints GitHub Actions warnings so the run page lists them. */
async function check(root, { ci }) {
  const lock = readLock(root);
  const head = latestCommit();
  const edited = [];
  const newer = [];
  for (const [appPath, entry] of Object.entries(lock.files)) {
    const full = join(root, appPath);
    if (!existsSync(full)) {
      edited.push(`${appPath} (missing)`);
      continue;
    }
    if (hash(readFileSync(full, 'utf8')) !== entry.sha256) edited.push(appPath);
    if (head !== lock.commit) {
      const text = await fetchTemplate(entry.from, head);
      if (text !== null && hash(adapt(text, entry.from, lock.values)) !== entry.sha256) {
        newer.push(appPath);
      }
    }
  }
  const say = (msg) => console.log(ci ? `::warning title=Template copy::${msg}` : msg);
  for (const p of edited) say(`${p} was changed here since it was copied from the template`);
  for (const p of newer)
    say(`${p}: the template has a newer version (node scripts/template-sync.mjs update)`);
  if (!edited.length && !newer.length) console.log('Every template copy matches the template.');
}

async function update(root) {
  const lock = readLock(root);
  const head = latestCommit();
  const skipped = [];
  let changed = 0;
  for (const [appPath, entry] of Object.entries(lock.files)) {
    const full = join(root, appPath);
    const current = existsSync(full) ? readFileSync(full, 'utf8') : null;
    if (current !== null && hash(current) !== entry.sha256) {
      skipped.push(appPath);
      continue;
    }
    const text = await fetchTemplate(entry.from, head);
    if (text === null) continue;
    const adapted = adapt(text, entry.from, lock.values);
    if (current !== adapted) {
      mkdirSync(dirname(full), { recursive: true });
      writeFileSync(full, adapted);
      changed += 1;
      console.log(`updated ${appPath}`);
    }
    entry.sha256 = hash(adapted);
  }
  // Shared files the template added since this app last synced.
  for (const [from, appPath] of Object.entries(FILES)) {
    if (lock.files[appPath]) continue;
    const text = await fetchTemplate(from, head);
    if (text === null) continue;
    console.log(`new in the template: ${from} (add it as ${appPath} if this app needs it)`);
  }
  lock.commit = head;
  writeLock(root, lock);
  for (const p of skipped)
    console.log(`kept ${p}: changed here, merge the template's version by hand`);
  console.log(`${changed} file(s) updated to template ${head.slice(0, 7)}.`);
}

async function init(root, valuesArg) {
  const head = latestCommit();
  const values = valuesArg ?? (existsSync(join(root, LOCK_FILE)) ? readLock(root).values : {});
  const files = {};
  for (const [from, appPath] of Object.entries(FILES)) {
    const full = join(root, appPath);
    if (existsSync(full)) files[appPath] = { from, sha256: hash(readFileSync(full, 'utf8')) };
  }
  writeLock(root, { template: TEMPLATE_REPO, commit: head, values, files });
  console.log(`Recorded ${Object.keys(files).length} template copies at ${head.slice(0, 7)}.`);
}

/** Placeholder values read from the app's own config (an app made before create-app.mjs). */
function valuesFromApp(root) {
  const conf = JSON.parse(readFileSync(join(root, 'src-tauri', 'tauri.conf.json'), 'utf8'));
  const name = conf.productName;
  return {
    APP_NAME: name,
    PRODUCT_NAME: name,
    APP_SLUG: name.toLowerCase(),
    IDENTIFIER: conf.identifier,
    DESCRIPTION: conf.bundle?.shortDescription ?? '',
    DEV_PORT: (conf.build?.devUrl ?? '').split(':').pop() ?? '',
    POPOVER_URL: 'tray.html',
    GITHUB_OWNER: 'iant4093',
    REPO_NAME: name,
  };
}

async function adopt(root) {
  const head = latestCommit();
  const values = valuesFromApp(root);
  const files = {};
  for (const [from, appPath] of Object.entries(FILES)) {
    const text = await fetchTemplate(from, head);
    if (text === null) continue;
    const adapted = adapt(text, from, values);
    const full = join(root, appPath);
    mkdirSync(dirname(full), { recursive: true });
    writeFileSync(full, adapted);
    files[appPath] = { from, sha256: hash(adapted) };
  }
  writeLock(root, { template: TEMPLATE_REPO, commit: head, values, files });
  console.log(
    `Wrote ${Object.keys(files).length} shared files from template ${head.slice(0, 7)}. Review git diff.`,
  );
}

const isMain = process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1];
if (isMain) {
  const [cmd = 'check', ...rest] = process.argv.slice(2);
  const root = process.cwd();
  const run = {
    check: () => check(root, { ci: rest.includes('--ci') }),
    update: () => update(root),
    init: () => init(root, existsSync(join(root, LOCK_FILE)) ? undefined : valuesFromApp(root)),
    adopt: () => adopt(root),
  }[cmd];
  if (!run) {
    console.error('Usage: node scripts/template-sync.mjs check [--ci] | update | init | adopt');
    process.exit(1);
  }
  run().catch((err) => {
    console.error(err.message ?? err);
    process.exit(1);
  });
}

// Used by create-app.mjs.
export { relative };
