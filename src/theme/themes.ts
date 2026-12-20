/**
 * Color themes for Codex Dark apps.
 *
 * A theme only changes colors: it tints the gray scale toward one hue and
 * picks an accent. Layout, sizes and fonts never change.
 *
 * How it works: every neutral gray in theme.css is written as
 * `var(--n-XX, #XXXXXX)`, where XX is the gray's level in hex. The default
 * theme sets nothing, so the fallback grays show exactly as before. Any other
 * theme sets all 256 `--n-XX` levels to tinted grays of the same lightness,
 * so text keeps its contrast, plus the `--accent*` variables.
 *
 * Import this module first in every window's entry file (main window, tray
 * mini view, toasts) so the theme is on before the first paint. Windows of the
 * same app follow a change made in any of them.
 *
 * The choice is saved twice: in localStorage, read at once for the first paint,
 * and through the app's `get_theme` / `set_theme` commands (desktop-shell/settings_file.rs)
 * in its settings.json, which survives updates when the web view's storage may not.
 */

import { invoke } from '@tauri-apps/api/core';

export type ThemeId =
  | 'default'
  | 'graphite'
  | 'nord'
  | 'midnight'
  | 'ocean'
  | 'forest'
  | 'mocha'
  | 'plum'
  | 'rose'
  | 'solar';

export interface Theme {
  id: ThemeId;
  name: string;
  /** OKLCH hue of the gray tint, in degrees. */
  hue: number;
  /** OKLCH chroma of the tint on dark grays (light grays get less). 0 keeps grays neutral. */
  chroma: number;
  /** Accent for primary buttons, switches, progress, focus rings and selection. */
  accent: string;
}

export const THEMES: readonly Theme[] = [
  { id: 'default', name: 'Default', hue: 0, chroma: 0, accent: '#e5e5e5' },
  { id: 'graphite', name: 'Graphite', hue: 0, chroma: 0, accent: '#8ab4f8' },
  { id: 'nord', name: 'Nord', hue: 250, chroma: 0.022, accent: '#88c0d0' },
  { id: 'midnight', name: 'Midnight', hue: 268, chroma: 0.028, accent: '#9aa9ff' },
  { id: 'ocean', name: 'Ocean', hue: 195, chroma: 0.022, accent: '#6fc6c8' },
  { id: 'forest', name: 'Forest', hue: 155, chroma: 0.018, accent: '#9fd4a8' },
  { id: 'mocha', name: 'Mocha', hue: 60, chroma: 0.016, accent: '#e0bd8f' },
  { id: 'plum', name: 'Plum', hue: 320, chroma: 0.024, accent: '#d1a7e3' },
  { id: 'rose', name: 'Rosé', hue: 10, chroma: 0.02, accent: '#eba9b4' },
  { id: 'solar', name: 'Solar', hue: 225, chroma: 0.026, accent: '#e2b856' },
];

export const DEFAULT_THEME: ThemeId = 'default';
const STORAGE_KEY = 'truong.theme';
const CHANNEL = 'truong-theme';

export function findTheme(id: string | null | undefined): Theme {
  return THEMES.find((t) => t.id === id) ?? THEMES[0];
}

// ---- color math (sRGB <-> OKLab) -------------------------------------------

const toLinear = (c: number) => (c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4);
const toGamma = (c: number) => (c <= 0.0031308 ? 12.92 * c : 1.055 * c ** (1 / 2.4) - 0.055);

function grayLightness(level: number): number {
  // OKLab L of a neutral gray: L = cbrt(linear luminance).
  return Math.cbrt(toLinear(level / 255));
}

function oklchToRgb(L: number, C: number, hDeg: number): [number, number, number] {
  const h = (hDeg * Math.PI) / 180;
  const a = C * Math.cos(h);
  const b = C * Math.sin(h);
  const l = (L + 0.3963377774 * a + 0.2158037573 * b) ** 3;
  const m = (L - 0.1055613458 * a - 0.0638541728 * b) ** 3;
  const s = (L - 0.0894841775 * a - 1.291485548 * b) ** 3;
  const r = 4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s;
  const g = -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s;
  const bl = -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s;
  return [r, g, bl].map((v) => Math.round(Math.min(1, Math.max(0, toGamma(v))) * 255)) as [
    number,
    number,
    number,
  ];
}

const hex2 = (n: number) => n.toString(16).padStart(2, '0');
const toHex = ([r, g, b]: [number, number, number]) => `#${hex2(r)}${hex2(g)}${hex2(b)}`;

function parseHex(hex: string): [number, number, number] {
  const h = hex.replace('#', '');
  const full =
    h.length === 3
      ? h
          .split('')
          .map((c) => c + c)
          .join('')
      : h;
  return [0, 2, 4].map((i) => parseInt(full.slice(i, i + 2), 16)) as [number, number, number];
}

/** WCAG relative luminance, for contrast checks. */
export function luminance(hex: string): number {
  const [r, g, b] = parseHex(hex).map((c) => toLinear(c / 255));
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

export function contrast(a: string, b: string): number {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
}

/** The tinted color that replaces neutral gray `level` (0-255) in a theme. */
export function tintedGray(theme: Theme, level: number): string {
  if (theme.chroma === 0 || level === 0 || level === 255) return toHex([level, level, level]);
  const L = grayLightness(level);
  // Full tint on dark surfaces, fading to a third of it on light text so text stays crisp.
  // Near-black grays can't hold much color, so the tint eases in there too.
  const C = theme.chroma * Math.min(1, L / 0.25) * (1 - 0.65 * Math.max(0, (L - 0.45) / 0.55));
  return toHex(oklchToRgb(L, C, theme.hue));
}

function mixHex(a: string, b: string, t: number): string {
  const pa = parseHex(a);
  const pb = parseHex(b);
  return toHex(
    [0, 1, 2].map((i) => Math.round(pa[i] + (pb[i] - pa[i]) * t)) as [number, number, number],
  );
}

/** CSS variables a theme sets. The default theme returns an empty map. */
export function themeVariables(theme: Theme): Record<string, string> {
  if (theme.id === DEFAULT_THEME) return {};
  const vars: Record<string, string> = {};
  if (theme.chroma > 0) {
    for (let level = 1; level < 255; level += 1) {
      vars[`--n-${hex2(level)}`] = tintedGray(theme, level);
    }
  }
  const dark = tintedGray(theme, 0x20);
  const text = contrast(theme.accent, dark) >= contrast(theme.accent, '#ffffff') ? dark : '#ffffff';
  vars['--accent'] = theme.accent;
  vars['--accent-hover'] = mixHex(theme.accent, '#ffffff', 0.18);
  vars['--accent-text'] = text;
  vars['--accent-ring'] = `${theme.accent}55`;
  vars['--accent-soft'] = mixHex(tintedGray(theme, 0x2c), theme.accent, 0.16);
  return vars;
}

// ---- applying and saving ----------------------------------------------------

let appliedKeys: string[] = [];
let switchTimer: number | undefined;

export function applyTheme(id: string | null | undefined): Theme {
  const theme = findTheme(id);
  if (typeof document === 'undefined') return theme;
  const root = document.documentElement;
  // Ease the colors over to a new theme (styling/codex-dark/motion.css); not on first paint.
  if (root.dataset.theme && root.dataset.theme !== theme.id) {
    root.classList.add('theme-switching');
    window.clearTimeout(switchTimer);
    switchTimer = window.setTimeout(() => root.classList.remove('theme-switching'), 320);
  }
  for (const key of appliedKeys) root.style.removeProperty(key);
  const vars = themeVariables(theme);
  for (const [key, value] of Object.entries(vars)) root.style.setProperty(key, value);
  appliedKeys = Object.keys(vars);
  root.dataset.theme = theme.id;
  return theme;
}

export function savedThemeId(): ThemeId {
  try {
    return findTheme(localStorage.getItem(STORAGE_KEY)).id;
  } catch {
    return DEFAULT_THEME;
  }
}

let channel: BroadcastChannel | null = null;
const listeners = new Set<(id: ThemeId) => void>();

function notify(id: ThemeId) {
  for (const listener of listeners) listener(id);
}

const inTauri = () => typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;

function saveLocal(id: ThemeId) {
  try {
    localStorage.setItem(STORAGE_KEY, id);
  } catch {
    /* storage can be off; the theme still applies for this session */
  }
}

/** Saves and applies a theme, and tells the app's other windows. */
export function setTheme(id: ThemeId): void {
  saveLocal(id);
  if (inTauri()) void invoke('set_theme', { id }).catch(() => {});
  applyTheme(id);
  channel?.postMessage(id);
  notify(id);
}

export function onThemeChange(listener: (id: ThemeId) => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

function follow(id: ThemeId) {
  if (document.documentElement.dataset.theme === id) return;
  applyTheme(id);
  notify(id);
}

/**
 * Brings the theme saved in the app's config folder back when the web view's
 * storage lost it (for example after an update), and moves a choice that only
 * the web view had into the config folder.
 */
export async function restoreSavedTheme(): Promise<void> {
  if (!inTauri()) return;
  try {
    const fromFile = await invoke<string | null>('get_theme');
    const local = savedThemeId();
    if (fromFile && findTheme(fromFile).id === fromFile) {
      if (fromFile !== local) {
        saveLocal(fromFile as ThemeId);
        follow(fromFile as ThemeId);
      }
    } else if (local !== DEFAULT_THEME) {
      await invoke('set_theme', { id: local });
    }
  } catch {
    /* an older build without the commands keeps using localStorage alone */
  }
}

if (typeof window !== 'undefined') {
  applyTheme(savedThemeId());
  void restoreSavedTheme();
  try {
    channel = new BroadcastChannel(CHANNEL);
    channel.onmessage = (event) => follow(findTheme(String(event.data)).id);
  } catch {
    channel = null;
  }
  window.addEventListener('storage', (event) => {
    if (event.key === STORAGE_KEY) follow(findTheme(event.newValue).id);
  });
  // A hidden popover may have missed a change; catch up when it shows again.
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'visible') follow(savedThemeId());
  });
}
