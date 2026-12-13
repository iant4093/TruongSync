import { useEffect, useState } from 'react';

/** True inside the desktop app; false in a browser or a test, where these calls do nothing. */
function isTauri(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
}

/** Loads the Tauri APIs only inside the desktop app. */
async function invoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (!isTauri()) throw new Error('Only available in the desktop app.');
  const core = await import('@tauri-apps/api/core');
  return core.invoke<T>(cmd, args);
}

async function listen<T>(event: string, handler: (ev: { payload: T }) => void): Promise<() => void> {
  if (!isTauri()) return () => {};
  const api = await import('@tauri-apps/api/event');
  return api.listen<T>(event, handler);
}

/** Mirrors `AutoUpdateStatus` in `auto_update.rs`. */
export interface AutoUpdateStatus {
  enabled: boolean;
  state: 'off' | 'checking' | 'upToDate' | 'waiting' | 'installing' | 'failed';
  version: string | null;
  detail: string | null;
}

export const AUTO_UPDATE_LABEL = 'Install updates automatically';

/** The line under the toggle, which says when updates install. */
export function autoUpdateDescription(appName: string): string {
  return `Installs new versions once you've been away from the computer for 10 minutes and nothing is running in ${appName}. ${appName} reopens the way you left it.`;
}

/** What the automatic updater is doing right now, in plain words, or null when off. */
export function describeAutoUpdate(status: AutoUpdateStatus | null): string | null {
  if (!status?.enabled) return null;
  const version = status.version ? `Version ${status.version}` : 'The update';
  switch (status.state) {
    case 'checking':
      return 'Checking for updates…';
    case 'upToDate':
      return status.detail
        ? "Couldn't check for updates just now. It tries again within the hour."
        : 'Up to date.';
    case 'waiting':
      return `${version} is ready. Waiting: ${status.detail ?? 'for a quiet moment'}.`;
    case 'installing':
      return status.version ? `Installing version ${status.version}…` : 'Installing the update…';
    case 'failed':
      return `${version} didn't install (${status.detail ?? 'unknown error'}). It tries again in a few hours.`;
    default:
      return null;
  }
}

/** Reads the setting and follows its status while mounted (no polling: the app sends changes). */
export function useAutoUpdate(onError?: (err: unknown, context: string) => void) {
  const [status, setStatus] = useState<AutoUpdateStatus | null>(null);
  useEffect(() => {
    if (!isTauri()) return;
    let stopped = false;
    let unlisten: (() => void) | undefined;
    void invoke<AutoUpdateStatus>('get_auto_update')
      .then((s) => {
        if (!stopped) setStatus(s);
      })
      .catch(() => {});
    void listen<AutoUpdateStatus>('auto-update-status', (ev) => setStatus(ev.payload)).then((fn) => {
      if (stopped) fn();
      else unlisten = fn;
    });
    return () => {
      stopped = true;
      unlisten?.();
    };
  }, []);

  const setEnabled = async (enabled: boolean) => {
    try {
      setStatus(await invoke<AutoUpdateStatus>('set_auto_update', { enabled }));
    } catch (err) {
      onError?.(err, 'Could not change automatic updates');
    }
  };

  return { status, setEnabled };
}

/**
 * Tells the app what the window is doing that an automatic update must not cut short (an
 * unsaved edit, an upload it runs itself), or null. Sends only when the reason changes.
 */
export function useAutoUpdateBusy(reason: string | null): void {
  useEffect(() => {
    if (!isTauri()) return;
    void invoke('set_auto_update_busy', { reason }).catch(() => {});
  }, [reason]);
}
