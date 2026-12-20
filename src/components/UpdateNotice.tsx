import { useEffect, useState } from 'react';

/** First check a little after launch, so start-up work goes first, then twice a day. */
export const UPDATE_FIRST_CHECK_MS = 45_000;
export const UPDATE_CHECK_INTERVAL_MS = 12 * 60 * 60 * 1000;

/**
 * Checks for an update shortly after launch and then twice a day, and returns the newer version
 * once one is found (checking then stops). `check` resolves to that version or null. Failures stay
 * quiet: the Settings check is where errors are shown. Installing stays the user's choice.
 */
export function useAutoUpdateCheck(
  check: () => Promise<string | null>,
  enabled = true,
): string | null {
  const [version, setVersion] = useState<string | null>(null);
  useEffect(() => {
    if (!enabled) return;
    let stopped = false;
    let timer: number | undefined;
    const run = async () => {
      let found: string | null = null;
      try {
        found = await check();
      } catch {
        // Offline or the feed is down: try again at the next interval.
      }
      if (stopped) return;
      if (found) setVersion(found);
      else timer = window.setTimeout(run, UPDATE_CHECK_INTERVAL_MS);
    };
    timer = window.setTimeout(run, UPDATE_FIRST_CHECK_MS);
    return () => {
      stopped = true;
      window.clearTimeout(timer);
    };
    // `check` is read once: the schedule runs for the life of the window.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [enabled]);
  return version;
}

/** A small "Update X available" notice in the bottom-right corner, with View and dismiss. */
export function UpdateNotice({
  check,
  onView,
  appName,
  hidden = false,
  enabled = true,
}: {
  check: () => Promise<string | null>;
  onView: () => void;
  appName: string;
  /** Hide it while the update controls are already on screen (for example in Settings). */
  hidden?: boolean;
  enabled?: boolean;
}) {
  const version = useAutoUpdateCheck(check, enabled);
  const [dismissed, setDismissed] = useState<string | null>(null);
  if (!version || hidden || dismissed === version) return null;
  return (
    <div
      role="status"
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
        {appName} {version} is available
      </span>
      <button type="button" className="button button-primary" onClick={onView}>
        View
      </button>
      <button
        type="button"
        aria-label="Dismiss update notice"
        onClick={() => setDismissed(version)}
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
