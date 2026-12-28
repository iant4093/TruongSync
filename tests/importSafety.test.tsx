import { it, expect, afterEach } from 'vitest';
import { fireEvent, render, screen, act, waitFor } from '@testing-library/react';
import { emit } from '@tauri-apps/api/event';
import { mockCommands, resetTauriMock } from './tauriMock';
import { useSyncStore } from '../src/store/useSyncStore';
import { ImportView } from '../src/components/views/ImportView';

afterEach(resetTauriMock);

const card = {
  mount_path: 'G:\\',
  label: 'S9300',
  volume_uuid: 'one',
  has_dcim: true,
  is_removable: true,
  writable: true,
  free_bytes: 1234,
  total_bytes: 9999,
  bus_protocol: 'USB',
};
const scan = {
  scan_id: 'scan-1',
  volume_uuid: card.volume_uuid,
  source_root: card.mount_path,
  files: [
    { filename: 'DSCN0020.JPG', captured_date: '2012-12-07' },
    { filename: 'DSCN0021.RAW', captured_date: '2012-12-08' },
  ],
  date_groups: [
    { date: '2012-12-07', raw_count: 0, jpeg_count: 1, video_count: 0, total_bytes: 1100 },
    { date: '2012-12-08', raw_count: 1, jpeg_count: 0, video_count: 0, total_bytes: 2200 },
  ],
  raw_count: 1,
  coolpix_raw_count: 1,
  jpeg_count: 1,
  video_count: 0,
  total_bytes: 3300,
  earliest_utc: null,
  latest_utc: null,
  ignored_mac_metadata_count: 0,
  zero_byte_files: [],
  unreadable_files: [],
};

function mockImport(commands: Parameters<typeof mockCommands>[0] = {}) {
  return mockCommands({
    get_bootstrap_info: () => ({ initial_import_volume: card.mount_path, on_battery: false }),
    get_settings: () => ({
      default_import_root: 'D:\\Photos',
      default_categories: ['Travel'],
      auto_open_on_sd_insert: false,
    }),
    list_import_presets: () => [
      {
        id: 'preset',
        name: 'photo',
        root_path: 'D:\\Photos',
        folder_template: '{ShootName}/{Type}',
        date_format: 'yyyy-MM-dd',
        raw_folder: 'RAW',
        jpeg_folder: 'JPEG',
        video_folder: 'VID',
        transfer_mode: 'move',
        auto_geotag: false,
        eject_after: false,
        auto_cloud_sync: true,
        auto_external_sync: true,
      },
    ],
    list_cloud_profiles: () => [
      { id: 'other', name: 'Old library', local_root: 'D:\\Photo', enabled: true },
      {
        id: 'valid',
        name: 'My library',
        local_root: 'D:\\Photos',
        enabled: true,
        schedule_mode: 'startup',
        schedule_action: 'sync',
      },
      {
        id: 'manual',
        name: 'Private',
        local_root: 'D:\\Photos',
        enabled: true,
        schedule_mode: 'manual',
        schedule_action: 'sync',
        remote_name: 'onedrive',
        remote_path: 'Photos',
      },
      {
        id: 'check',
        name: 'Check only',
        local_root: 'D:\\Photos',
        enabled: true,
        schedule_mode: 'daily',
        schedule_action: 'check',
      },
    ],
    list_external_profiles: () => [
      { id: 'old', name: 'Old drive', local_root: 'C:\\Other', enabled: true },
      {
        id: 'drive',
        name: 'Travel backup',
        local_root: 'D:\\Photos',
        enabled: true,
        schedule_mode: 'on_connect',
        schedule_action: 'check',
        volume_uuid: 'archive',
        volume_label: 'USB',
      },
    ],
    list_jobs: () => [],
    check_tools: () => ({
      exiftool: { available: true },
      rclone: { available: true },
      rclone_remotes: [],
    }),
    list_volumes: () => [card],
    scan_card: () => scan,
    preflight_import: ({ convertCoolpixRawToDng }) => ({
      source_readable: true,
      source_writable: true,
      space_ok: true,
      zero_byte_files: [],
      warnings: [],
      blockers: [],
      dest_free_bytes: 9999999,
      required_bytes: convertCoolpixRawToDng ? 8192 : 2200,
    }),
    ...commands,
  });
}

it('opens Import on card launch, preflights selected dates and drops the preview on a same-letter swap', async () => {
  const calls = mockImport();
  useSyncStore.setState({ activeNav: 'cloud' });
  await useSyncStore.getState().init();
  expect(useSyncStore.getState().activeNav).toBe('import');
  render(<ImportView />);
  fireEvent.click(await screen.findByRole('checkbox', { name: '2012-12-07' }));
  fireEvent.change(screen.getByPlaceholderText('Shoot name for this date'), {
    target: { value: 'Trip' },
  });
  const button = screen.getByRole('button', { name: /Import & Move/ }) as HTMLButtonElement;
  await waitFor(() => expect(button.disabled).toBe(false));
  expect(button.textContent).toContain('8.0 KB');
  expect((screen.getByRole('button', { name: 'Old library' }) as HTMLButtonElement).disabled).toBe(
    true,
  );
  expect(screen.getByRole('button', { name: 'My library' }).classList.contains('is-selected')).toBe(
    true,
  );
  expect((screen.getByRole('button', { name: /Old drive/ }) as HTMLButtonElement).disabled).toBe(
    true,
  );
  fireEvent.click(screen.getByRole('checkbox', { name: /Convert Coolpix/ }));
  await waitFor(() =>
    expect(calls).toContainEqual([
      'preflight_import',
      expect.objectContaining({
        dates: ['2012-12-08'],
        scanId: 'scan-1',
        isMove: true,
        convertCoolpixRawToDng: false,
      }),
    ]),
  );
  expect(calls.filter(([cmd]) => cmd === 'scan_card')).toHaveLength(1);
  await act(async () => {
    await emit('volumes-changed', [{ ...card, label: 'Other card', volume_uuid: 'two' }]);
  });
  expect(screen.queryByRole('button', { name: /Import & Move/ })).toBeNull();
  expect(screen.queryByDisplayValue('Trip')).toBeNull();
});

it('requires explicit backup choices for manual and check-only profiles and locks options during Move', async () => {
  let finish!: (value: unknown) => void;
  const calls = mockImport({
    run_import_pipeline: () =>
      new Promise((resolve) => {
        finish = resolve;
      }),
  });
  const store = useSyncStore.getState();
  await Promise.all([store.refreshSettings(), store.refreshProfiles()]);
  useSyncStore.setState({ volumes: [card], pendingAutoImportPath: card.mount_path });
  render(<ImportView />);
  fireEvent.click(await screen.findByRole('checkbox', { name: '2012-12-07' }));
  fireEvent.change(screen.getByPlaceholderText('Shoot name for this date'), {
    target: { value: 'Trip' },
  });
  const start = screen.getByRole('button', { name: /Import & Move/ }) as HTMLButtonElement;
  expect(screen.getByText(/entire folder.*before backups finish/)).toBeTruthy();
  await waitFor(() => expect(start.disabled).toBe(false));
  for (const name of [/Private.*onedrive.*Photos/, /Check only/, /Travel backup/]) {
    expect(screen.getByRole('button', { name }).classList.contains('is-selected')).toBe(false);
  }
  fireEvent.click(screen.getByRole('button', { name: /Travel backup/ }));
  expect(start.disabled).toBe(true);
  expect(screen.getByText(/Travel backup.*disconnected/)).toBeTruthy();
  const backup = {
    ...card,
    mount_path: 'X:\\',
    volume_uuid: 'ARCHIVE',
    label: 'USB',
    has_dcim: false,
  };
  act(() => useSyncStore.setState({ volumes: [card, { ...backup, writable: false }] }));
  expect(start.disabled).toBe(true);
  expect(screen.getByText(/Travel backup.*read-only/)).toBeTruthy();
  act(() => useSyncStore.setState({ volumes: [card, backup] }));
  await waitFor(() => expect(start.disabled).toBe(false));
  fireEvent.click(start);
  expect(calls).toContainEqual([
    'run_import_pipeline',
    {
      req: expect.objectContaining({
        is_move: true,
        cloud_profile_ids: ['valid'],
        external_profile_ids: ['drive'],
      }),
    },
  ]);
  for (const input of [
    screen.getByDisplayValue('Trip'),
    screen.getByRole('checkbox', { name: /Convert Coolpix/ }),
    screen.getByRole('button', { name: /Travel backup/ }),
  ]) {
    expect(input.matches(':disabled')).toBe(true);
  }
  await act(async () =>
    finish({
      ejected: true,
      import: {
        files_moved: 1,
        files_skipped: 0,
        files_failed: 0,
        bytes_transferred: 8192,
        duration_ms: 50,
      },
      notes: [],
    }),
  );
  expect(await screen.findByText(/Import finished/)).toBeTruthy();
});
