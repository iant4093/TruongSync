// Small behaviors every window of every app gets. Call once at the top of each page's entry file:
//   installAppShell({ appName: 'TruongSync', main: true });   // main.tsx
//   installAppShell({ appName: 'TruongSync' });               // tray-main.tsx, toast-main.tsx
//
// Every window:
// - Spellcheck is off in every text box, so paths, names and codes get no red underlines.
// - Images, links and icons can't be dragged out of the window by accident. Anything marked
//   draggable="true" (and what is inside it) still drags.
// - F5, Ctrl/Cmd+R and the web view's own find bar (Ctrl/Cmd+F) are off, so a stray key can't
//   reload the window and lose what is on screen.
// - Ctrl+Q quits on Windows, through `quit.rs` (asks first while something is running). On Mac,
//   Cmd+Q is the app menu's Quit item, which `quit.rs` replaces.
// - The web view's own right-click menu (Reload, Back, Print, Inspect) is off outside text
//   fields. `ContextMenu.tsx` shows the app's own menu instead where it is mounted.
// - Uncaught errors and failed promises go to the error log (`error_log.rs`), at most one copy
//   of the same message every 10 seconds.
// Main window only (`main: true`):
// - Ctrl/Cmd+1 to 9 open the sidebar pages in order (`.sidebar-nav .nav-item`, sub-items skipped).
// - Ctrl/Cmd+F, or / while not typing, puts the cursor in the page's search box
//   (`input[type="search"]`). A page's own handler wins if it already handled the key.
// - Ctrl/Cmd+W does what the window's close button does.
// - The window title follows the open sidebar page: "TruongSync · Activity".
// The page needs `core:window:allow-close` and `core:window:allow-set-title`.
import { invoke } from '@tauri-apps/api/core';
import { getCurrentWindow } from '@tauri-apps/api/window';

const inTauri = () => typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;

const isTyping = (target: EventTarget | null) =>
  target instanceof Element &&
  ((target instanceof HTMLElement && target.isContentEditable) ||
    target.closest('input, textarea, select, [contenteditable="true"]') !== null);

const onScreen = (el: HTMLElement) => el.getClientRects().length > 0;

const dialogOpen = () =>
  document.querySelector('[role="dialog"], [role="alertdialog"], .modal-backdrop') !== null;

function focusSearch(): boolean {
  const boxes = Array.from(
    document.querySelectorAll<HTMLInputElement>('input[type="search"]:not([disabled])'),
  ).filter(onScreen);
  // A search box inside an open dialog comes first, then the page's own.
  const box = boxes.find((b) => b.closest('[role="dialog"]')) ?? boxes[0];
  if (!box) return false;
  box.focus();
  box.select();
  return true;
}

function openPage(index: number): boolean {
  const items = Array.from(
    document.querySelectorAll<HTMLElement>('.sidebar-nav .nav-item:not(.nav-sub)'),
  ).filter(onScreen);
  const item = items[index];
  if (!item || (item as HTMLButtonElement).disabled) return false;
  item.click();
  return true;
}

function pageLabel(): string {
  const active = document.querySelector<HTMLElement>('.sidebar-nav .nav-item.is-active');
  if (!active) return '';
  const label = active.querySelector('span')?.textContent ?? active.textContent ?? '';
  return label.trim();
}

function followPageInTitle(appName: string) {
  let last = '';
  let watched: Element | null = null;
  let queued = false;
  const schedule = () => {
    if (queued) return;
    queued = true;
    requestAnimationFrame(() => {
      queued = false;
      update();
    });
  };
  // Watches only the sidebar, so the rest of the page can change freely at no cost.
  const observer = new MutationObserver(schedule);
  const update = () => {
    const nav = document.querySelector('.sidebar-nav');
    if (nav !== watched) {
      observer.disconnect();
      watched = nav;
      if (nav) {
        observer.observe(nav, {
          subtree: true,
          childList: true,
          attributes: true,
          attributeFilter: ['class'],
        });
      }
    }
    const label = pageLabel();
    const title = label && label !== appName ? `${appName} · ${label}` : appName;
    if (title === last) return;
    last = title;
    document.title = title;
    if (inTauri())
      void getCurrentWindow()
        .setTitle(title)
        .catch(() => {});
  };
  // The sidebar mounts after the first render and can be replaced, so look again after input too.
  window.addEventListener('click', schedule, true);
  window.addEventListener('keyup', schedule, true);
  window.addEventListener('focus', schedule);
  schedule();
  window.setTimeout(schedule, 1000);
}

const isMac = () => /Mac/i.test(navigator.platform || navigator.userAgent);

/** Sends an error to `logs/errors.log`; never throws. */
export function logError(source: string, error: unknown) {
  if (!inTauri()) return;
  const message =
    error instanceof Error
      ? `${error.message}${error.stack ? ` | ${error.stack.split('\n').slice(1, 4).join(' | ')}` : ''}`
      : String(error);
  void invoke('log_error', { source, message: message.slice(0, 2000) }).catch(() => {});
}

function reportUncaughtErrors() {
  const lastSent = new Map<string, number>();
  const send = (source: string, error: unknown) => {
    const key = String(error instanceof Error ? error.message : error);
    const now = Date.now();
    if ((lastSent.get(key) ?? 0) > now - 10_000) return;
    if (lastSent.size > 50) lastSent.clear();
    lastSent.set(key, now);
    logError(source, error);
  };
  window.addEventListener('error', (event) => send('window', event.error ?? event.message));
  window.addEventListener('unhandledrejection', (event) => send('promise', event.reason));
}

let installed = false;

export function installAppShell({ appName, main = false }: { appName: string; main?: boolean }) {
  if (installed) return;
  installed = true;

  // `spellcheck` is inherited, so one attribute covers every text box, now and later.
  document.documentElement.setAttribute('spellcheck', 'false');

  document.addEventListener(
    'dragstart',
    (event) => {
      const target = event.target;
      if (!(target instanceof Element)) return; // dragging selected text stays as it is
      if (target.closest('[draggable="true"]')) return;
      if (target.closest('img, a, svg')) event.preventDefault();
    },
    true,
  );

  // In a plain browser (TruongPhoto's web page) these keys stay the browser's own.
  if (inTauri()) {
    reportUncaughtErrors();
    // On window, bubble phase: runs after a page's own menu (ContextMenu.tsx listens on
    // document, a list's row menu on its element), which mark the event handled.
    window.addEventListener('contextmenu', (event) => {
      if (event.defaultPrevented || isTyping(event.target)) return;
      event.preventDefault();
    });
    window.addEventListener(
      'keydown',
      (event) => {
        const mod = event.ctrlKey || event.metaKey;
        const key = event.key.toLowerCase();
        // Ctrl+Q quits on Windows; on Mac the menu's Cmd+Q does.
        if (
          event.ctrlKey &&
          !event.metaKey &&
          !event.altKey &&
          !event.shiftKey &&
          (key === 'q' || event.code === 'KeyQ') &&
          !event.repeat &&
          !isMac()
        ) {
          event.preventDefault();
          void invoke('request_quit').catch(() => {});
          return;
        }
        // Reload keys: reloading the page throws away what is on screen.
        if (
          event.key === 'F5' ||
          (mod && !event.altKey && (key === 'r' || event.code === 'KeyR'))
        ) {
          event.preventDefault();
          return;
        }
        // The web view's find bar: Ctrl/Cmd+F goes to the app's own search box instead (below).
        if (mod && !event.altKey && !event.shiftKey && (key === 'f' || event.code === 'KeyF')) {
          event.preventDefault();
        }
      },
      true,
    );
  }

  if (!main) return;

  window.addEventListener('keydown', (event) => {
    if (event.defaultPrevented && !(event.ctrlKey || event.metaKey)) return;
    const mod = event.ctrlKey || event.metaKey;
    const key = event.key.toLowerCase();
    if (mod && !event.altKey && !event.shiftKey && (key === 'f' || event.code === 'KeyF')) {
      if (inTauri()) focusSearch();
      return;
    }
    if (event.defaultPrevented) return;
    if (mod && !event.altKey && !event.shiftKey && (key === 'w' || event.code === 'KeyW')) {
      if (!inTauri()) return;
      event.preventDefault();
      void getCurrentWindow()
        .close()
        .catch(() => {});
      return;
    }
    if (mod && !event.altKey && !event.shiftKey && /^Digit[1-9]$/.test(event.code)) {
      if (event.repeat || dialogOpen()) return;
      if (openPage(Number(event.code.slice(5)) - 1)) event.preventDefault();
      return;
    }
    if (event.key === '/' && !mod && !event.altKey && !isTyping(event.target) && !dialogOpen()) {
      if (focusSearch()) event.preventDefault();
    }
  });

  followPageInTitle(appName);
}
