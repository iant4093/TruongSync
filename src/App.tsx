import React, { useEffect, useLayoutEffect, useRef } from 'react';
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
  { error: Error | null }
> {
  state = { error: null as Error | null };
  static getDerivedStateFromError(error: Error) {
    return { error };
  }
  componentDidCatch(error: Error) {
    console.error('View crashed:', error);
  }
  componentDidUpdate(prev: { resetKey: string }) {
    if (this.state.error && prev.resetKey !== this.props.resetKey) {
      this.setState({ error: null });
    }
  }
  render() {
    if (this.state.error) {
      return (
        <div className="empty-state">
          <h3>This view ran into a problem</h3>
          <p>{this.state.error.message}</p>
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
  return <Badge tone="info">{message}</Badge>;
};

export const App: React.FC = () => {
  const activeNav = useSyncStore((s) => s.activeNav);
  const onBattery = useSyncStore((s) => Boolean(s.bootstrap?.on_battery));
  const init = useSyncStore((s) => s.init);
  const viewportRef = useRef<HTMLDivElement>(null);
  const scrollByTabRef = useRef<Partial<Record<NavTab, number>>>({});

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
            {onBattery && (
              <Badge tone="warn">
                <BatteryCharging size={12} /> Battery
              </Badge>
            )}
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
              <ViewErrorBoundary resetKey={activeNav}><MemoImportView /></ViewErrorBoundary>
            </div>
            <div style={{ display: activeNav === 'geotag' ? undefined : 'none' }}>
              <ViewErrorBoundary resetKey={activeNav}><MemoGeotagView /></ViewErrorBoundary>
            </div>
            <div style={{ display: activeNav === 'cloud' ? undefined : 'none' }}>
              <ViewErrorBoundary resetKey={activeNav}><MemoCloudSyncView /></ViewErrorBoundary>
            </div>
            <div style={{ display: activeNav === 'backup' ? undefined : 'none' }}>
              <ViewErrorBoundary resetKey={activeNav}><MemoDriveBackupView /></ViewErrorBoundary>
            </div>
            <div style={{ display: activeNav === 'activity' ? undefined : 'none' }}>
              <ViewErrorBoundary resetKey={activeNav}><MemoActivityView /></ViewErrorBoundary>
            </div>
            <div style={{ display: activeNav === 'settings' ? undefined : 'none' }}>
              <ViewErrorBoundary resetKey={activeNav}><MemoSettingsView /></ViewErrorBoundary>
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
