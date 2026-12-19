import React, { useEffect, useState } from 'react';
import { THEMES, type ThemeId, onThemeChange, savedThemeId, setTheme, tintedGray } from './themes';

/**
 * Settings row that picks one of the color themes. The 10 swatches always sit in
 * even rows (5 + 5, or 2 per row in a narrow panel). Drop it into the
 * Appearance (or General) section of Settings. Styles live in
 * styling/codex-dark/theme.css under "Theme picker".
 */
export const ThemePicker: React.FC = () => {
  const [current, setCurrent] = useState<ThemeId>(savedThemeId);
  useEffect(() => onThemeChange(setCurrent), []);

  return (
    <div className="theme-picker-frame">
      <div className="theme-picker" role="radiogroup" aria-label="Theme">
        {THEMES.map((theme) => (
          <button
            key={theme.id}
            type="button"
            role="radio"
            aria-checked={current === theme.id}
            className={`theme-swatch${current === theme.id ? ' is-selected' : ''}`}
            onClick={() => setTheme(theme.id)}
          >
            <span
              className="theme-swatch-preview"
              style={{ background: tintedGray(theme, 0x24), borderColor: tintedGray(theme, 0x3a) }}
              aria-hidden="true"
            >
              <span style={{ background: tintedGray(theme, 0x17) }} />
              <span style={{ background: theme.accent }} />
            </span>
            <span className="theme-swatch-name">{theme.name}</span>
          </button>
        ))}
      </div>
    </div>
  );
};
