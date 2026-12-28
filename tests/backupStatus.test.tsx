import { afterEach, expect, it } from 'vitest';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { CloudSyncView } from '../src/components/views/CloudSyncView';
import { DriveBackupView } from '../src/components/views/DriveBackupView';
import { useSyncStore } from '../src/store/useSyncStore';
import { useFeedback } from '../src/store/feedback';
import { mockCommands, resetTauriMock } from './tauriMock';

afterEach(resetTauriMock);
afterEach(() => useFeedback.getState().clearAll());

async function openBackup(
  target: string,
  differences = {},
  commands: Parameters<typeof mockCommands>[0] = {},
) {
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
    stale_after_days: 33,
    remote_name: 'archive',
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
    ...differences,
  };
  const calls = mockCommands({
    get_settings: () => ({ stale_warning_days: 21 }),
    check_tools: () => ({
      rclone: { available: true },
      rclone_config_exists: true,
      rclone_remotes: ['work', 'archive'],
    }),
    list_import_presets: () => [],
    list_jobs: () => [],
    list_external_profiles: () => [{ ...profile }],
    list_cloud_profiles: () => [{ ...profile }],
    verify_cloud_cmd: () => report,
    verify_external_cmd: () => report,
    ...commands,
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
  await Promise.all([
    refresh(),
    useSyncStore.getState().refreshSettings(),
    useSyncStore.getState().refreshTools(),
  ]);
  render(target === 'cloud' ? <CloudSyncView /> : <DriveBackupView />);
  return { profile, calls, refresh };
}

it.each(['cloud', 'drive'])(
  'clears a stale %s report when a scheduled check fails',
  async (target) => {
    const { profile, refresh } = await openBackup(target);
    fireEvent.click(screen.getByRole('button', { name: /^Check( Differences)?$/ }));
    expect(await screen.findByText(/42 up to date/)).toBeTruthy();
    profile.last_status = 'failed';
    profile.last_error = 'Library unavailable';
    await act(refresh);
    expect(screen.getByText('Library unavailable')).toBeTruthy();
    expect(screen.queryByText(/42 up to date/)).toBeNull();
  },
);

it.each(['cloud', 'drive'])(
  'keeps %s conflicts visible ahead of long transfer lists',
  async (target) => {
    const uploads = Array.from({ length: 151 }, (_, i) => ({
      direction: 'upload',
      rel_path: 'photo-' + i + '.jpg',
      local_bytes: 10,
    }));
    await openBackup(target, {
      to_push: uploads,
      missing_on_remote: uploads,
      conflicts: [{ direction: 'conflict', rel_path: 'DSCN0020.DNG', note: 'Different contents' }],
    });
    fireEvent.click(screen.getByRole('button', { name: /^Check( Differences)?$/ }));
    expect(await screen.findByText('DSCN0020.DNG')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: /Show more/ }));
    expect(screen.getByText('photo-150.jpg')).toBeTruthy();
  },
);

it.each(['cloud', 'drive'])(
  'uses the reminder setting only for new %s profiles',
  async (target) => {
    await openBackup(target);
    fireEvent.click(screen.getByRole('button', { name: /Add Folder|Add Backup Drive/ }));
    expect(screen.getByDisplayValue('21')).toBeTruthy();
    if (target === 'cloud') {
      expect(screen.getByText('Choose account…')).toBeTruthy();
      expect(screen.getByText('Cloud folder')).toBeTruthy();
    }
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    expect(screen.getByDisplayValue('33')).toBeTruthy();
  },
);

it('requires a choice between multiple cloud accounts and saves the chosen one', async () => {
  const { calls } = await openBackup('cloud', {}, { save_cloud_profile: () => 'new' });
  fireEvent.click(screen.getByRole('button', { name: 'Add Folder' }));
  fireEvent.change(screen.getByPlaceholderText('~/Pictures/Photo Dump'), {
    target: { value: '/photos' },
  });
  const save = screen.getByRole('button', { name: 'Save' });
  fireEvent.click(save);
  expect(calls.some(([cmd]) => cmd === 'save_cloud_profile')).toBe(false);
  fireEvent.click(screen.getByRole('combobox', { name: 'Cloud account' }));
  fireEvent.click(screen.getByRole('option', { name: 'archive' }));
  await act(async () => {
    fireEvent.click(save);
  });
  expect(calls).toContainEqual([
    'save_cloud_profile',
    {
      profile: expect.objectContaining({
        remote_name: 'archive',
        stale_after_days: 21,
      }),
    },
  ]);
});

it('asks before downloading backup-only files and cancels only that cloud check', async () => {
  let cancel!: () => void;
  const pending = new Promise((_, reject) => {
    cancel = () => reject('Sync cancelled.');
  });
  const { calls } = await openBackup(
    'cloud',
    {},
    {
      verify_cloud_cmd: ({ deepMd5 }) =>
        deepMd5
          ? pending
          : {
              checked_at: '2026-12-01T12:00:00Z',
              up_to_date_count: 0,
              pending_bytes: 0,
              size_only_count: 0,
              full_check_download_count: 2,
              missing_on_remote: [],
              missing_on_local: [],
              backfill_updates: [],
              conflicts: [],
              tombstoned_local: [{ rel_path: 'a.jpg' }, { rel_path: 'b.jpg' }],
            },
      cancel_active_job: () => {
        cancel();
        return true;
      },
    },
  );
  fireEvent.click(screen.getByRole('button', { name: 'Check' }));
  fireEvent.click(await screen.findByRole('button', { name: 'Full Check' }));
  expect(useFeedback.getState().confirm?.title).toMatch(/Download 2/);
  expect(calls.filter(([cmd]) => cmd === 'verify_cloud_cmd')).toHaveLength(1);
  await act(async () => useFeedback.getState().answer(true));
  fireEvent.click(await screen.findByRole('button', { name: 'Cancel Check' }));
  await waitFor(() =>
    expect(calls).toContainEqual(['cancel_active_job', { jobId: 'verify-cloud:test' }]),
  );
  expect(await screen.findByRole('button', { name: 'Check' })).toBeTruthy();
  expect(useFeedback.getState().toasts.at(-1)?.tone).toBe('info');
});

it('points users to Full Check after a sync with unverified files', async () => {
  await openBackup(
    'cloud',
    {},
    {
      sync_cloud_cmd: () => ({
        uploaded_count: 0,
        downloaded_count: 0,
        unverified_count: 1,
        failed_count: 0,
        conflicts_count: 0,
      }),
    },
  );
  fireEvent.click(screen.getByRole('button', { name: 'Sync Now' }));
  await waitFor(() =>
    expect(useFeedback.getState().toasts.at(-1)).toMatchObject({
      tone: 'info',
      message: expect.stringContaining('Full Check'),
    }),
  );
});
