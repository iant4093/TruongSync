import React, { useEffect } from 'react';
import {
  Activity,
  CloudUpload,
  HardDrive,
  HardDriveDownload,
  MapPin,
  Settings as SettingsIcon,
} from 'lucide-react';
import { isTauri } from '../lib/tauri';
import { useSyncStore } from '../store/useSyncStore';
import type { NavTab } from '../types/api';
import { StatusBanner } from './Feedback';

const NAV_ITEMS: ReadonlyArray<
  readonly [NavTab, string, React.ComponentType<{ size?: number; strokeWidth?: number }>]
> = [
  ['import', 'Import', HardDriveDownload],
  ['geotag', 'Geotag', MapPin],
  ['cloud', 'Cloud Sync', CloudUpload],
  ['backup', 'Drive Backup', HardDrive],
  ['activity', 'Activity', Activity],
];

const nativeMacTitlebar = typeof navigator !== 'undefined' && /Mac/.test(navigator.platform);

export const Sidebar: React.FC = () => {
  const activeNav = useSyncStore((s) => s.activeNav);
  const setActiveNav = useSyncStore((s) => s.setActiveNav);
  const volumes = useSyncStore((s) => s.volumes);
  const volumesLoadedFlag = useSyncStore((s) => s.volumesLoadedFlag);
  const cloudProfiles = useSyncStore((s) => s.cloudProfiles);
  const hasActiveJob = useSyncStore((s) => s.activeProgress !== null);
  const tools = useSyncStore((s) => s.tools);
  const toolsError = useSyncStore((s) => s.toolsError);
  const toolsChecked = useSyncStore((s) => s.toolsChecked);
  const refreshTools = useSyncStore((s) => s.refreshTools);
  const toolsReady = toolsChecked || tools !== null;

  // Revalidate tools when the tray app window regains visibility. ONE
  // listener (visibilitychange; focus fires alongside and duplicated
  // probes on every alt-tab) plus a 10s throttle.
  const lastToolsRefreshRef = React.useRef(0);
  useEffect(() => {
    const onShow = () => {
      if (document.visibilityState !== 'visible') return;
      const now = Date.now();
      if (now - lastToolsRefreshRef.current < 10_000) return;
      lastToolsRefreshRef.current = now;
      void refreshTools();
    };
    document.addEventListener('visibilitychange', onShow);
    return () => {
      document.removeEventListener('visibilitychange', onShow);
    };
  }, [refreshTools]);

  const sdReady = volumes.filter((v) => v.has_dcim && v.writable).length;
  const sdCount = volumes.filter((v) => v.has_dcim).length;
  const enabledCloud = cloudProfiles.filter((p) => p.enabled);
  const driveConnected = Boolean(
    tools?.rclone.available &&
      tools?.rclone_config_exists &&
      enabledCloud.some((p) =>
        (tools?.rclone_remotes ?? []).includes(p.remote_name.trim().replace(/:$/, '')),
      ),
  );
  const isStale = (p: (typeof cloudProfiles)[number]) => {
    if (
      p.last_status === 'failed' ||
      p.last_status === 'behind' ||
      p.last_status === 'needs_review' ||
      p.last_status === 'partial'
    ) {
      return true;
    }
    // Mirror FreshnessBadge: base = NEWER of sync/verify; no valid base ⇒
    // stale (a verify-only profile must not read Pending forever, and an
    // unparseable timestamp must not read Ready).
    const candidates = [p.last_sync_at, p.last_verify_at]
      .map((t) => (t ? Date.parse(t) : NaN))
      .filter((n) => Number.isFinite(n));
    if (candidates.length === 0) return true;
    const ageMs = Date.now() - Math.max(...candidates);
    return ageMs >= p.stale_after_days * 86_400_000;
  };
  const staleCloud = enabledCloud.some(isStale);
  const remotesError = tools?.remotes_error ?? null;
  const toolsUnknown = Boolean(toolsError || remotesError);

  return (
    <aside className="app-sidebar">
      {isTauri() && nativeMacTitlebar && <div className="sidebar-titlebar" data-tauri-drag-region />}
      <div className="app-brand" data-tauri-drag-region>
        <img src="/app-icon.png" width={23} height={23} alt="" />
        <span>TruongSync</span>
      </div>
      <nav aria-label="Primary navigation" className="sidebar-nav">
        {NAV_ITEMS.map(([key, label, Icon]) => (
          <button
            key={key}
            type="button"
            aria-current={activeNav === key ? 'page' : undefined}
            className={`nav-item ${activeNav === key ? 'is-active' : ''}`}
            onClick={() => setActiveNav(key)}
          >
            <Icon size={16} strokeWidth={1.6} />
            <span>{label}</span>
          </button>
        ))}

        <div className="sidebar-spacer" />
        <StatusBanner />

        <button
          type="button"
          className={`sidebar-resources ${activeNav === 'activity' ? 'is-active' : ''}`}
          onClick={() => setActiveNav('activity')}
        >
          <div className="resource-row">
            <span>SD Cards</span>
            <span>
              {isTauri() && !volumesLoadedFlag
                ? 'Checking…'
                : sdReady > 0
                  ? `${sdReady} ready${sdCount > sdReady ? ` · ${sdCount - sdReady} read-only` : ''}`
                  : sdCount > 0
                    ? `${sdCount} (read-only)`
                    : 'None'}
            </span>
          </div>
          <div className="resource-row">
            <span>Drive</span>
            <span className="row" style={{ gap: 5 }}>
              <span
                className={`ws-dot ${
                  !toolsReady || toolsUnknown
                    ? ''
                    : driveConnected
                      ? staleCloud
                        ? 'is-warn'
                        : 'is-connected'
                      : ''
                }`}
                aria-hidden="true"
              />
              <span>
                {!toolsReady
                  ? 'Checking…'
                  : toolsUnknown
                    ? 'Check failed'
                    : driveConnected
                      ? staleCloud
                        ? 'Pending'
                        : 'Ready'
                      : 'Not linked'}
              </span>
            </span>
          </div>
          <div className="resource-row">
            <span>Queue</span>
            <span>{hasActiveJob ? 'Running…' : 'Idle'}</span>
          </div>
        </button>

        <button
          type="button"
          aria-current={activeNav === 'settings' ? 'page' : undefined}
          className={`nav-item ${activeNav === 'settings' ? 'is-active' : ''}`}
          onClick={() => setActiveNav('settings')}
        >
          <SettingsIcon size={16} strokeWidth={1.6} />
          <span>Settings</span>
        </button>
      </nav>
    </aside>
  );
};
