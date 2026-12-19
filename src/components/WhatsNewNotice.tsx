import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { getVersion } from '@tauri-apps/api/app';

/** How long the notice stays if it is left alone. */
const WHATS_NEW_MS = 20_000;

let change: Promise<string | null> | null = null;

/**
 * The new version once, on the first start after an update (`take_version_change` in
 * `desktop-shell/about.rs`), or null. Asked once per page load.
 */
function versionAfterUpdate(): Promise<string | null> {
  if (!('__TAURI_INTERNALS__' in window)) return Promise.resolve(null);
  change ??= invoke<string | null>('take_version_change')
    .then((previous) => (previous ? getVersion() : null))
    .catch(() => null);
  return change;
}

/**
 * "Updated to TruongSync v1.0.135" in the bottom-right corner, once after each update, with a
 * button that opens that version's release notes. Mount it once in the main window.
 */
export function WhatsNewNotice({ appName }: { appName: string }) {
  const [version, setVersion] = useState<string | null>(null);
  useEffect(() => {
    let alive = true;
    void versionAfterUpdate().then((v) => {
      if (alive) setVersion(v);
    });
    return () => {
      alive = false;
    };
  }, []);
  useEffect(() => {
    if (!version) return;
    const timer = window.setTimeout(() => setVersion(null), WHATS_NEW_MS);
    return () => window.clearTimeout(timer);
  }, [version]);
  if (!version) return null;
  return (
    <div
      role="status"
      className="whats-new-notice"
      style={{
        position: 'fixed',
        right: 16,
        bottom: 16,
        zIndex: 2000,
        display: 'flex',
        alignItems: 'center',
        gap: 10,
        padding: '8px 8px 8px 12px',
        borderRadius: 8,
        background: 'var(--surface-card, #1d1f26)',
        border: '1px solid var(--border, rgba(255, 255, 255, 0.08))',
        boxShadow: '0 6px 24px rgba(0, 0, 0, 0.35)',
        color: 'var(--text-secondary, #a6acb8)',
        fontSize: 12,
      }}
    >
      <span>
        Updated to {appName} v{version}
      </span>
      <button
        type="button"
        className="button button-primary"
        onClick={() => {
          setVersion(null);
          void invoke('open_release_notes').catch(() => {});
        }}
      >
        What&apos;s new
      </button>
      <button
        type="button"
        aria-label="Dismiss"
        onClick={() => setVersion(null)}
        style={{
          border: 0,
          background: 'transparent',
          color: 'var(--text-secondary, #a6acb8)',
          cursor: 'pointer',
          fontSize: 14,
          lineHeight: 1,
          padding: '2px 4px',
        }}
      >
        ×
      </button>
    </div>
  );
}
