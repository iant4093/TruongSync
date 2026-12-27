import { afterEach, expect, it } from 'vitest';
import { act, fireEvent, render, screen } from '@testing-library/react';
import { CloudSyncView } from '../src/components/views/CloudSyncView';
import { DriveBackupView } from '../src/components/views/DriveBackupView';
import { useSyncStore } from '../src/store/useSyncStore';
import { mockCommands, resetTauriMock } from './tauriMock';

afterEach(resetTauriMock);

it.each(['cloud', 'drive'])(
  'clears a stale %s report when a scheduled check fails',
  async (target) => {
    const checked = '2026-12-01T12:00:00Z';
    const profile = {
      id: 'test',
      name: 'Photos',
      enabled: true,
      last_status: 'up_to_date',
      last_verify_at: checked,
      last_error: null as string | null,
      volume_uuid: 'drive',
      volume_label: 'Backup',
    };
    const report = {
      checked_at: checked,
      up_to_date_count: 42,
      size_only_count: 0,
      pending_bytes: 0,
      volume_connected: true,
      to_push: [],
      to_pull: [],
      missing_on_local: [],
      missing_on_remote: [],
      tombstoned_local: [],
      backfill_updates: [],
      conflicts: [],
      cross_path_duplicates: [],
      duplicate_remote_paths: [],
    };
    mockCommands({
      list_import_presets: () => [],
      list_external_profiles: () => [{ ...profile }],
      list_cloud_profiles: () => [{ ...profile }],
      verify_cloud_cmd: () => report,
      verify_external_cmd: () => report,
    });
    useSyncStore.setState({
      volumes: [
        {
          mount_path: 'X:\\',
          label: 'Backup',
          volume_uuid: 'drive',
          is_removable: true,
          has_dcim: false,
          writable: true,
          total_bytes: 10000,
          free_bytes: 5000,
          bus_protocol: 'USB',
        },
      ],
    });
    const refresh = useSyncStore.getState().refreshProfiles;
    await refresh();
    render(target === 'cloud' ? <CloudSyncView /> : <DriveBackupView />);
    fireEvent.click(screen.getByRole('button', { name: /^Check( Differences)?$/ }));
    expect(await screen.findByText(/42 up to date/)).toBeTruthy();
    profile.last_status = 'failed';
    profile.last_error = 'Library unavailable';
    await act(refresh);
    expect(screen.getByText('Library unavailable')).toBeTruthy();
    expect(screen.queryByText(/42 up to date/)).toBeNull();
  },
);
