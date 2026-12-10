import React, { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { BatteryCharging } from 'lucide-react';
import { isTauri } from './lib/tauri';
import { useSyncStore } from './store/useSyncStore';
import type { NavTab } from './types/api';
import { ContextMenuHost } from './components/ContextMenuHost';
import { FeedbackHost } from './components/Feedback';
import { Sidebar } from './components/Sidebar';
import { Badge } from './components/ui';
import { WindowsCaptionButtons, ensureWindowStateWatcher, isWindowsPlatform } from './components/WindowControls';
import { ActivityView, JobInspectorDrawer } from './components/views/ActivityView';
import { CloudSyncView } from './components/views/CloudSyncView';
import { DriveBackupView } from './components/views/DriveBackupView';
import { GeotagView } from './components/views/GeotagView';
import { ImportView } from './components/views/ImportView';
import { SettingsView } from './components/views/SettingsView';

const nativeMacTitlebar = typeof navigator !== 'undefined' && /Mac/.test(navigator.platform);
const windowsCaption = !nativeMacTitlebar && isWindowsPlatform();

const NAV_TITLES: Record<NavTab, string> = {
  import: 'SD Card Import',
  geotag: 'EXIF GPS Geotagging',
  cloud: 'Cloud Backup',
  backup: 'External Drive Backup',
  activity: 'Activity & History',
  settings: 'Settings',
};

const MemoImportView = React.memo(ImportView);
const MemoGeotagView = React.memo(GeotagView);
const MemoCloudSyncView = React.memo(CloudSyncView);
const MemoDriveBackupView = React.memo(DriveBackupView);
const MemoActivityView = React.memo(ActivityView);
const MemoSettingsView = React.memo(SettingsView);

class ViewErrorBoundary extends React.Component<
  { resetKey: string; children: React.ReactNode },
  { error: Error | null; hasError: boolean }
> {
  state = { error: null as Error | null, hasError: false };
  static getDerivedStateFromError(error: unknown) {
    // Mirror main.tsx's root boundary: normalize non-Error throws (Tauri
    // IPC rejects with strings; falsy throws must still engage the
    // fallback via the separate flag — a truthy-Error-only check missed them).
    const normalized =
      error instanceof Error ? error : new Error(String(error ?? 'Unknown error'));
    return { error: normalized, hasError: true };
  }
  componentDidCatch(error: unknown) {
    console.error('View crashed:', error);
  }
  componentDidUpdate(prev: { resetKey: string }) {
    if (this.state.hasError && prev.resetKey !== this.props.resetKey) {
      this.setState({ error: null, hasError: false });
    }
  }
  render() {
    if (this.state.hasError) {
      return (
        <div className="empty-state">
          <h3>This view ran into a problem</h3>
          <p>{this.state.error?.message}</p>
          <button type="button" className="button" onClick={() => window.location.reload()}>
            Reload TruongSync
          </button>
        </div>
      );
    }
    return this.props.children;
  }
}

const HeaderProgressBadge: React.FC = () => {
  const message = useSyncStore((s) => s.activeProgress?.message ?? null);
  if (!message) return null;
  return (
    <Badge tone="info" title={message}>
      {message}
    </Badge>
  );
};

export const App: React.FC = () => {
  const activeNav = useSyncStore((s) => s.activeNav);
  const battery = useSyncStore((s) => s.bootstrap?.on_battery);
  const init = useSyncStore((s) => s.init);
  const viewportRef = useRef<HTMLDivElement>(null);
  const scrollByTabRef = useRef<Partial<Record<NavTab, number>>>({});
  // Per-tab reset epochs: a crashed view resets only when ITS tab is
  // re-entered, not on every unrelated tab switch.
  const [tabEpochs, setTabEpochs] = useState<Partial<Record<NavTab, number>>>({});
  useEffect(() => {
    setTabEpochs((prev) => ({ ...prev, [activeNav]: (prev[activeNav] ?? 0) + 1 }));
  }, [activeNav]);

  useLayoutEffect(() => {
    const vp = viewportRef.current;
    if (!vp) return;
    vp.scrollTop = scrollByTabRef.current[activeNav] ?? 0;
  }, [activeNav]);

  useEffect(() => {
    void init();
    if (isTauri()) {
      ensureWindowStateWatcher();
      if (windowsCaption) {
        document.documentElement.classList.add('tauri-frameless');
        document.body.classList.add('tauri-transparent');
      }
    }
  }, [init]);

  const frameClass = [
    'app-window-frame studio-shell',
    nativeMacTitlebar ? 'native-titlebar' : '',
    windowsCaption ? 'windows-caption' : '',
  ]
    .filter(Boolean)
    .join(' ');

  return (
    <div className={frameClass}>
      <Sidebar />
      <main className="workspace">
        <header className="workspace-header" data-tauri-drag-region>
          <span className="workspace-title" data-tauri-drag-region>
            {NAV_TITLES[activeNav]}
          </span>
          <div className="workspace-controls">
            <HeaderProgressBadge />
            {battery === true && (
              <Badge tone="warn">
                <BatteryCharging size={12} /> Battery
              </Badge>
            )}
            {battery === null && <Badge tone="muted">Battery unknown</Badge>}
          </div>
          {isTauri() && windowsCaption && <WindowsCaptionButtons />}
        </header>

        <div className="workspace-body">
          <div
            className="content-viewport"
            ref={viewportRef}
            onScroll={(e) => {
              scrollByTabRef.current[activeNav] = e.currentTarget.scrollTop;
            }}
          >
            <div style={{ display: activeNav === 'import' ? undefined : 'none' }}>
              <ViewErrorBoundary resetKey={`import:${tabEpochs.import ?? 0}`}><MemoImportView /></ViewErrorBoundary>
            </div>
            <div style={{ display: activeNav === 'geotag' ? undefined : 'none' }}>
              <ViewErrorBoundary resetKey={`geotag:${tabEpochs.geotag ?? 0}`}><MemoGeotagView /></ViewErrorBoundary>
            </div>
            <div style={{ display: activeNav === 'cloud' ? undefined : 'none' }}>
              <ViewErrorBoundary resetKey={`cloud:${tabEpochs.cloud ?? 0}`}><MemoCloudSyncView /></ViewErrorBoundary>
            </div>
            <div style={{ display: activeNav === 'backup' ? undefined : 'none' }}>
              <ViewErrorBoundary resetKey={`backup:${tabEpochs.backup ?? 0}`}><MemoDriveBackupView /></ViewErrorBoundary>
            </div>
            <div style={{ display: activeNav === 'activity' ? undefined : 'none' }}>
              <ViewErrorBoundary resetKey={`activity:${tabEpochs.activity ?? 0}`}><MemoActivityView /></ViewErrorBoundary>
            </div>
            <div style={{ display: activeNav === 'settings' ? undefined : 'none' }}>
              <ViewErrorBoundary resetKey={`settings:${tabEpochs.settings ?? 0}`}><MemoSettingsView /></ViewErrorBoundary>
            </div>
          </div>
        </div>
      </main>
      <JobInspectorDrawer />
      <ContextMenuHost />
      <FeedbackHost />
    </div>
  );
};
