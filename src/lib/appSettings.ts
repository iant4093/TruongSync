// The front end's side of `settings.json` (`settings_file.rs`): read once before the first paint,
// then read from memory and saved in the background.
//
//   // main.tsx and tray-main.tsx, before rendering:
//   await loadAppSettings();
//   importLocalStorage({ 'clips.volume': 'ui.volume' }); // once, from the old web storage
//
//   const volume = getSetting('ui.volume', 1);
//   setSetting('ui.volume', 0.5);
//
// Outside the app (tests, TruongPhoto's web page) it falls back to the web view's storage.
// Apps keep it at src/lib/appSettings.ts.
import { invoke } from '@tauri-apps/api/core';

type Json = null | boolean | number | string | Json[] | { [key: string]: Json };

const inTauri = () => typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
const LOCAL_PREFIX = 'truong.settings.';

let values: Record<string, Json> = {};
const pending = new Map<string, ReturnType<typeof setTimeout>>();

/** Reads every setting once. Never throws: a failed read starts from defaults. */
export async function loadAppSettings(): Promise<void> {
  if (!inTauri()) return;
  // A window closing within the quarter second still saves what was just changed.
  window.addEventListener('pagehide', () => {
    for (const [key, timer] of pending) {
      clearTimeout(timer);
      void invoke('settings_set', { key, value: values[key] ?? null }).catch(() => {});
    }
    pending.clear();
  });
  try {
    values = (await invoke<Record<string, Json>>('settings_all')) ?? {};
  } catch {
    values = {};
  }
}

export function getSetting<T extends Json>(key: string, fallback: T): T {
  if (!inTauri()) {
    try {
      const raw = localStorage.getItem(LOCAL_PREFIX + key);
      return raw === null ? fallback : (JSON.parse(raw) as T);
    } catch {
      return fallback;
    }
  }
  return key in values ? (values[key] as T) : fallback;
}

/**
 * Saves one setting (`null` removes it). Quick repeats (a volume slider) are saved once, a
 * quarter second after the last; `{ now: true }` saves at once (a page change, a crash).
 */
export function setSetting(key: string, value: Json, options?: { now?: boolean }): void {
  if (!inTauri()) {
    try {
      if (value === null) localStorage.removeItem(LOCAL_PREFIX + key);
      else localStorage.setItem(LOCAL_PREFIX + key, JSON.stringify(value));
    } catch {
      /* storage full or blocked: the setting just isn't kept */
    }
    return;
  }
  if (value === null) delete values[key];
  else values[key] = value;
  const timer = pending.get(key);
  if (timer) clearTimeout(timer);
  if (options?.now) {
    pending.delete(key);
    void invoke('settings_set', { key, value }).catch(() => {});
    return;
  }
  pending.set(
    key,
    setTimeout(() => {
      pending.delete(key);
      void invoke('settings_set', { key, value }).catch(() => {});
    }, 250),
  );
}

/**
 * Brings over choices kept only in the web view's storage before settings.json, once per key:
 * `{ oldLocalStorageKey: settingsKey }`. JSON values come over as they were, anything else as
 * text. The old keys are left alone so an older build still finds them.
 */
export function importLocalStorage(map: Record<string, string>): void {
  if (!inTauri()) return;
  for (const [oldKey, key] of Object.entries(map)) {
    if (key in values) continue;
    let raw: string | null = null;
    try {
      raw = localStorage.getItem(oldKey);
    } catch {
      raw = null;
    }
    if (raw === null) continue;
    let value: Json;
    try {
      value = JSON.parse(raw) as Json;
    } catch {
      value = raw;
    }
    setSetting(key, value);
  }
}
