import React, { useEffect, useState } from 'react';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { isTauri } from '../lib/tauri';
import { notifyError } from '../store/feedback';

export const isWindowsPlatform = (): boolean =>
  typeof navigator !== 'undefined' && /Win/.test(navigator.platform);

type AppWindow = ReturnType<typeof getCurrentWindow>;

const Glyph: React.FC<{ kind: 'minimize' | 'maximize' | 'restore' | 'close' }> = ({ kind }) => (
  <svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true" fill="none" stroke="currentColor" strokeWidth="1" shapeRendering="crispEdges">
    {kind === 'minimize' && <path d="M0 5.5h10" />}
    {kind === 'maximize' && <rect x="0.5" y="0.5" width="9" height="9" rx="1" />}
    {kind === 'restore' && (
      <>
        <rect x="0.5" y="2.5" width="7" height="7" rx="1" />
        <path d="M2.5 2.5V1.5a1 1 0 0 1 1-1h5a1 1 0 0 1 1 1v5a1 1 0 0 1-1 1h-1" />
      </>
    )}
    {kind === 'close' && <path d="M0.5 0.5l9 9M9.5 0.5l-9 9" shapeRendering="geometricPrecision" />}
  </svg>
);

let sharedMaximized = false;
let sharedFullscreen = false;
const listeners = new Set<(m: boolean) => void>();
let initialized = false;
let syncSeq = 0;

let watcherRetryTimer: number | undefined;

/// Single sequenced writer of maximized/fullscreen state (shared vars +
/// html classes + listener notify). The caption maximize handler routes
/// through this instead of writing state itself unsequenced.
export function requestWindowStateSync(): void {
  const mySeq = ++syncSeq;
  try {
    const win = getCurrentWindow();
    void Promise.all([
      win.isMaximized().catch(() => sharedMaximized),
      win.isFullscreen().catch(() => sharedFullscreen),
    ]).then(([m, fs]) => {
      if (mySeq !== syncSeq) return;
      sharedMaximized = m;
      sharedFullscreen = fs;
      document.documentElement.classList.toggle('is-maximized', m);
      document.documentElement.classList.toggle('is-fullscreen', fs);
      listeners.forEach((fn) => fn(m));
    });
  } catch {
    // ignore
  }
}

export function ensureWindowStateWatcher(): void {
  if (initialized || !isTauri()) return;
  // Synchronous claim: App + CaptionButtons effects fire in the same commit
  // — claiming only in .then() registered duplicate permanent listeners.
  initialized = true;
  const sync = () => requestWindowStateSync();
  sync();
  try {
    void getCurrentWindow()
      .onResized(sync)
      .catch((err) => {
        initialized = false;
        console.error('Window resize watcher failed to register:', err);
        // Backoff retry: no other caller re-invokes us after a rejection,
        // which would leave glyphs/classes stale forever.
        window.clearTimeout(watcherRetryTimer);
        watcherRetryTimer = window.setTimeout(() => ensureWindowStateWatcher(), 2000);
      });
  } catch {
    initialized = false;
    window.clearTimeout(watcherRetryTimer);
    watcherRetryTimer = window.setTimeout(() => ensureWindowStateWatcher(), 2000);
  }
}

export const WindowsCaptionButtons: React.FC<{
  // Crash-fallback surface: the toast host is unmounted with the crashed
  // tree, so callers there pass onActionError to render failures inline.
  // Normal surfaces omit it and keep using notifyError toasts.
  onActionError?: (message: string) => void;
}> = ({ onActionError }) => {
  const [maximized, setMaximized] = useState(sharedMaximized);
  const run = (fn: (w: AppWindow) => Promise<unknown>) => () => {
    if (!isTauri()) return;
    const report = (err: unknown) => {
      console.error('Window action failed:', err);
      if (onActionError) {
        onActionError(err instanceof Error ? err.message : String(err));
      } else {
        notifyError(err, 'Window action failed');
      }
    };
    try {
      void fn(getCurrentWindow()).catch(report);
    } catch (err) {
      report(err);
    }
  };
  useEffect(() => {
    if (!isTauri()) return;
    ensureWindowStateWatcher();
    listeners.add(setMaximized);
    return () => {
      listeners.delete(setMaximized);
    };
  }, []);
  return (
    <div className="caption-buttons">
      <button type="button" className="caption-button" aria-label="Minimize" onClick={run((w) => w.minimize())}>
        <Glyph kind="minimize" />
      </button>
      <button
        type="button"
        className="caption-button"
        aria-label={maximized ? 'Restore' : 'Maximize'}
        onClick={run(async (w) => {
          await w.toggleMaximize();
          requestWindowStateSync();
        })}
      >
        <Glyph kind={maximized ? 'restore' : 'maximize'} />
      </button>
      <button type="button" className="caption-button caption-close" aria-label="Close" title="Close" onClick={run((w) => w.close())}>
        <Glyph kind="close" />
      </button>
    </div>
  );
};
