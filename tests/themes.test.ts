// @vitest-environment jsdom
import { describe, expect, it } from 'vitest';
import {
  THEMES,
  applyTheme,
  contrast,
  setTheme,
  themeVariables,
  tintedGray,
} from '../src/theme/themes';

describe('color themes', () => {
  it('offers 10 themes and keeps the default look unchanged', () => {
    expect(THEMES).toHaveLength(10);
    expect(themeVariables(THEMES[0])).toEqual({});
  });

  it('keeps text readable in every theme', () => {
    for (const theme of THEMES) {
      expect(contrast(tintedGray(theme, 0xed), tintedGray(theme, 0x20))).toBeGreaterThan(12);
      expect(contrast(tintedGray(theme, 0x9a), tintedGray(theme, 0x24))).toBeGreaterThan(4.5);
      const vars = themeVariables(theme);
      if (vars['--accent-text'])
        expect(contrast(theme.accent, vars['--accent-text'])).toBeGreaterThan(4.5);
    }
  });

  it('applies, saves and clears theme variables', () => {
    setTheme('nord');
    expect(document.documentElement.dataset.theme).toBe('nord');
    expect(document.documentElement.style.getPropertyValue('--n-20')).not.toBe('');
    expect(localStorage.getItem('truong.theme')).toBe('nord');
    applyTheme('default');
    expect(document.documentElement.style.getPropertyValue('--n-20')).toBe('');
    expect(document.documentElement.style.getPropertyValue('--accent')).toBe('');
  });
});

describe('theme saved in the app settings folder', () => {
  it('brings the saved theme back when the web view storage lost it', async () => {
    const { restoreSavedTheme, applyTheme: apply } = await import('../src/theme/themes');
    localStorage.removeItem('truong.theme');
    apply('default');
    const calls: string[] = [];
    (window as unknown as { __TAURI_INTERNALS__: unknown }).__TAURI_INTERNALS__ = {
      invoke: async (cmd: string) => {
        calls.push(cmd);
        return cmd === 'get_theme' ? 'mocha' : null;
      },
    };
    await restoreSavedTheme();
    expect(calls).toContain('get_theme');
    expect(localStorage.getItem('truong.theme')).toBe('mocha');
    expect(document.documentElement.dataset.theme).toBe('mocha');
    delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  });
});
