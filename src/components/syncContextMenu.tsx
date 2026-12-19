// TruongSync's own right-click items, shown below the shared Cut/Copy/Paste items.
import React from 'react';
import { Copy, Eye, HardDriveDownload, RefreshCw } from 'lucide-react';
import { api } from '../lib/tauri';
import { notifyError, notifySuccess } from '../store/feedback';
import { useSyncStore } from '../store/useSyncStore';
import type { ContextMenuItem } from './ContextMenu';
import { EjectIcon } from './syncUi';

const copy = (text: string) => navigator.clipboard.writeText(text);

export function syncMenuItems(target: EventTarget | null): ContextMenuItem[] {
  const el = target instanceof Element ? target : null;
  const store = useSyncStore.getState();

  // A drive or SD card.
  const volEl = el?.closest<HTMLElement>('[data-context-volume-path]');
  const volPath = volEl?.dataset.contextVolumePath;
  if (volPath) {
    const volLabel = volEl?.dataset.contextVolumeLabel || volPath;
    return [
      {
        label: `Scan "${volLabel}"`,
        icon: <HardDriveDownload size={14} />,
        run: () => {
          store.setActiveNav('import');
          store.setPendingAutoImportPath(volPath);
        },
      },
      {
        label: `Safely Eject "${volLabel}"`,
        icon: <EjectIcon size={14} />,
        run: async () => {
          try {
            await api.cancelActiveJob('card-scan').catch(() => false);
            await api.ejectVolume(volPath);
            notifySuccess(`Safely ejected "${volLabel}".`);
            await store.refreshVolumes();
          } catch (err) {
            notifyError(err, `Failed to eject "${volLabel}"`);
          }
        },
      },
      { label: 'Copy Drive Path', icon: <Copy size={14} />, run: () => copy(volPath) },
      { label: 'Refresh Drives', icon: <RefreshCw size={14} />, run: () => store.refreshVolumes() },
    ];
  }

  // A run on the Activity page.
  const jobEl = el?.closest<HTMLElement>('[data-context-job-id]');
  const jobId = jobEl?.dataset.contextJobId;
  if (jobId) {
    const jobTitle = jobEl?.dataset.contextJobTitle;
    return [
      {
        label: 'View Run Details',
        icon: <Eye size={14} />,
        run: () => store.setInspectorJobId(jobId),
      },
      ...(jobTitle
        ? [{ label: 'Copy Run Title', icon: <Copy size={14} />, run: () => copy(jobTitle) }]
        : []),
      { label: 'Refresh Activity', icon: <RefreshCw size={14} />, run: () => store.refreshJobs() },
    ];
  }

  // Anywhere else: refresh what the page shows.
  switch (store.activeNav) {
    case 'activity':
      return [
        {
          label: 'Refresh Activity',
          icon: <RefreshCw size={14} />,
          run: () => store.refreshJobs(),
        },
      ];
    case 'cloud':
      return [
        {
          label: 'Refresh Cloud Sync',
          icon: <RefreshCw size={14} />,
          run: async () => {
            await Promise.all([store.refreshProfiles(), store.refreshTools()]);
          },
        },
      ];
    case 'settings':
      return [];
    default:
      return [
        {
          label: 'Refresh Drives',
          icon: <RefreshCw size={14} />,
          run: () => store.refreshVolumes(),
        },
      ];
  }
}

export const syncMenuError = (err: unknown, title: string) => notifyError(err, title);
