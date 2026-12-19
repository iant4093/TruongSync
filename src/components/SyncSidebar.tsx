import React from 'react';
import { Activity, CloudUpload, HardDrive, HardDriveDownload, MapPin } from 'lucide-react';
import { useSyncStore } from '../store/useSyncStore';
import type { NavTab } from '../types/api';
import { Sidebar, type SidebarPage } from './Sidebar';

const PAGES: ReadonlyArray<SidebarPage<NavTab>> = [
  { key: 'import', label: 'Import', icon: HardDriveDownload },
  { key: 'geotag', label: 'Geotag', icon: MapPin },
  { key: 'cloud', label: 'Cloud Sync', icon: CloudUpload },
  { key: 'backup', label: 'Drive Backup', icon: HardDrive },
  { key: 'activity', label: 'Activity', icon: Activity },
];

export const SyncSidebar: React.FC = () => {
  const activeNav = useSyncStore((s) => s.activeNav);
  const setActiveNav = useSyncStore((s) => s.setActiveNav);
  const sdCount = useSyncStore((s) => s.volumes.filter((v) => v.has_dcim).length);
  const staleCloud = useSyncStore((s) =>
    s.cloudProfiles.some(
      (p) =>
        p.last_status === 'failed' ||
        p.last_status === 'behind' ||
        p.last_status === 'needs_review',
    ),
  );
  const hasActiveJob = useSyncStore((s) => s.activeProgress !== null);
  const driveConnected = useSyncStore((s) =>
    Boolean(s.tools?.rclone.available && s.tools?.rclone_config_exists),
  );
  const toolsReady = useSyncStore((s) => s.toolsChecked || s.tools !== null);

  const driveValue = !toolsReady
    ? 'Checking…'
    : driveConnected
      ? staleCloud
        ? 'Pending'
        : 'Ready'
      : 'Not linked';

  return (
    <Sidebar
      appName="TruongSync"
      pages={PAGES}
      active={activeNav}
      onSelect={setActiveNav}
      status={{
        page: 'activity',
        rows: [
          { label: 'SD Cards', value: sdCount > 0 ? `${sdCount} ready` : 'None' },
          {
            label: 'Drive',
            value: driveValue,
            dot: driveConnected ? (staleCloud ? 'warn' : 'ok') : 'off',
          },
          { label: 'Queue', value: hasActiveJob ? 'Running…' : 'Idle' },
        ],
      }}
    />
  );
};
