// Reopens the app on the page it was closed on. Saved in settings.json (`appSettings.ts`) as
// `lastPage`. Apps keep it at src/lib/lastPage.ts.
//
//   // the store's first value, after `await loadAppSettings()` in main.tsx:
//   activeNav: initialPage(['import', 'sync', 'history', 'settings'] as const, 'import'),
//   // wherever the page changes (or one effect on the page value):
//   rememberPage(page);
//
// - Settings is never reopened: leaving on Settings reopens the page before it.
// - A page this version doesn't have (renamed, removed) opens the app's first page.
// - A page that needs something gone (an unplugged drive, a deleted collection) is the app's to
//   check: pass `isAvailable`.
// - If a page crashes, `ErrorBoundary.tsx` calls `forgetLastPage()`, so the next start opens on
//   the first page instead of crashing again.
import { getSetting, setSetting } from './appSettings';

const KEY = 'lastPage';
const NEVER_REOPEN = ['settings'];

export function initialPage<T extends string>(
  pages: readonly T[],
  fallback: T,
  isAvailable: (page: T) => boolean = () => true,
): T {
  const saved = getSetting<string | null>(KEY, null);
  const page = pages.find((p) => p === saved);
  if (!page || NEVER_REOPEN.includes(page)) return fallback;
  try {
    return isAvailable(page) ? page : fallback;
  } catch {
    return fallback;
  }
}

export function rememberPage(page: string): void {
  if (!page || NEVER_REOPEN.includes(page)) return;
  if (getSetting<string | null>(KEY, null) === page) return;
  setSetting(KEY, page, { now: true });
}

export function forgetLastPage(): void {
  setSetting(KEY, null, { now: true });
}
