import { it, expect, afterEach } from 'vitest';
import { fireEvent, render, screen, act, waitFor } from '@testing-library/react';
import { emit } from '@tauri-apps/api/event';
import { mockCommands, resetTauriMock } from './tauriMock';
import { useSyncStore } from '../src/store/useSyncStore';
import { useFeedback } from '../src/store/feedback';
import { ImportView } from '../src/components/views/ImportView';

afterEach(async () => {
  await resetTauriMock();
  useFeedback.getState().clearAll();
});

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
    pin_import_scan: () => null,
    release_import_scan: () => null,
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
  await act(async () => fireEvent.click(start));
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
  await act(async () => finish(summary));
  expect(await screen.findByText(/Import finished/)).toBeTruthy();
});

const secondCard = { ...card, mount_path: 'H:\\', label: 'Second card', volume_uuid: 'two' };
const thirdCard = { ...card, mount_path: 'I:\\', label: 'Third card', volume_uuid: 'three' };
const summary = {
  ejected: true,
  import: {
    files_moved: 1,
    files_skipped: 0,
    files_failed: 0,
    bytes_transferred: 8192,
    duration_ms: 50,
  },
  notes: [],
};
const handoff = {
  job_id: 'first',
  scan_id: 'scan-one',
  files_transferred: 1,
  files_failed: 0,
  ejected: false,
};

async function setupCards(volumes: (typeof card)[]) {
  const finishes: Array<(summary: unknown) => void> = [];
  const failures: Array<(error: Error) => void> = [];
  const calls = mockImport({
    list_volumes: () => volumes,
    scan_card: ({ sourceRoot }) => {
      const mounted = volumes.find((v) => v.mount_path === sourceRoot)!;
      return {
        ...scan,
        source_root: mounted.mount_path,
        scan_id: `scan-${mounted.volume_uuid}`,
        volume_uuid: mounted.volume_uuid,
      };
    },
    run_import_pipeline: () =>
      new Promise((resolve, reject) => {
        finishes.push(resolve);
        failures.push(reject);
      }),
    cancel_active_job: () => true,
  });
  const store = useSyncStore.getState();
  await Promise.all([store.refreshSettings(), store.refreshProfiles()]);
  useSyncStore.setState({ volumes, pendingAutoImportPath: card.mount_path });
  render(<ImportView />);
  await nameShoot('Morning');
  await submitShoot(/^Import & Move/);
  return {
    store,
    finishes,
    failures,
    calls,
    requests: () => calls.filter(([cmd]) => cmd === 'run_import_pipeline').map(([, args]) => args),
    changeVolumes(next: (typeof card)[], pendingAutoImportPath: string | null = null) {
      volumes = next;
      act(() => useSyncStore.setState({ volumes, pendingAutoImportPath }));
    },
  };
}

async function nameShoot(title: string) {
  fireEvent.click(await screen.findByRole('checkbox', { name: '2012-12-07' }));
  fireEvent.change(screen.getByPlaceholderText('Shoot name for this date'), {
    target: { value: title },
  });
}

async function submitShoot(name: RegExp) {
  const start = await screen.findByRole('button', { name });
  await waitFor(() => expect(start.matches(':disabled')).toBe(false));
  await act(async () => fireEvent.click(start));
}

it('imports a replacement card during the first upload and keeps progress and cancellation separate', async () => {
  const { store, calls, finishes, requests, changeVolumes } = await setupCards([card]);
  const progress = {
    job_kind: 'pipeline',
    job_id: 'first',
    stage: 'geotag',
    message: 'Writing GPS',
    files_done: 0,
    files_total: 1,
    bytes_done: 0,
    bytes_total: 0,
    speed_bps: 0,
  };
  act(() => store.setActiveProgress(progress));
  expect(screen.getByText('Writing GPS')).toBeTruthy();
  expect(screen.getByDisplayValue('Morning').matches(':disabled')).toBe(true);
  changeVolumes([{ ...secondCard, mount_path: card.mount_path }], card.mount_path);
  await nameShoot('Evening');
  expect(calls.filter(([cmd]) => cmd === 'scan_card')).toHaveLength(2);
  expect(screen.getByRole('button', { name: /^Queue/ })).toBeTruthy();
  expect(requests()).toHaveLength(1);
  const upload = { ...progress, stage: 'cloud', message: 'Uploading Morning' };
  await act(async () => {
    await emit('import-stage-complete', handoff);
    store.setActiveProgress(upload);
  });
  expect(await screen.findByText('Uploading Morning')).toBeTruthy();
  await submitShoot(/^Import & Move/);
  expect(finishes).toHaveLength(2);
  expect(requests()).toEqual(
    ['scan-one', 'scan-two'].map((id) => ({
      req: expect.objectContaining({ scan_id: id, cloud_profile_ids: ['valid'] }),
    })),
  );
  await act(async () => {
    store.setActiveProgress({
      ...progress,
      job_id: 'second',
      stage: 'import',
      message: 'Copying Evening',
    });
    store.setActiveProgress(upload);
    await emit('import-stage-complete', handoff);
  });
  expect(screen.getByText('Copying Evening')).toBeTruthy();
  expect(screen.getByDisplayValue('Evening').matches(':disabled')).toBe(true);
  fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
  expect(calls).toContainEqual(['cancel_active_job', { jobId: 'second' }]);
  await act(async () => finishes[0]({ ...summary, notes: ['Morning finished'] }));
  expect(screen.queryByText(/Morning finished/)).toBeNull();
  expect(screen.getByDisplayValue('Evening').matches(':disabled')).toBe(true);
  expect(calls.filter(([cmd]) => cmd === 'scan_card')).toHaveLength(2);
  await act(async () => finishes[1]({ ...summary, cancelled: true }));
  expect(screen.getByText(/Import cancelled/)).toBeTruthy();
  act(() => store.setActiveProgress(null));
});

it('runs queued cards in order with their saved options while the first upload continues', async () => {
  const { calls, requests, finishes } = await setupCards([card, secondCard, thirdCard]);
  fireEvent.click(screen.getByText(secondCard.label));
  await nameShoot('Afternoon');
  fireEvent.click(screen.getByRole('checkbox', { name: /Convert Coolpix/ }));
  await submitShoot(/^Queue/);
  expect(calls).toContainEqual(['pin_import_scan', { scanId: 'scan-two' }]);

  fireEvent.click(screen.getByText(thirdCard.label));
  await nameShoot('Evening');
  const convert = screen.getByRole('checkbox', { name: /Convert Coolpix/ }) as HTMLInputElement;
  if (!convert.checked) fireEvent.click(convert);
  await submitShoot(/^Queue/);
  expect(calls).toContainEqual(['pin_import_scan', { scanId: 'scan-three' }]);
  expect(requests()).toHaveLength(1);

  await act(async () => emit('import-stage-complete', handoff));
  expect(requests()).toHaveLength(2);
  await act(async () => emit('import-stage-complete', handoff));
  expect(requests()).toHaveLength(2);
  // No backup handoff for the second card. Its final result must start the third.
  await act(async () => finishes[1](summary));
  const expected = [
    [card, 'Morning', true],
    [secondCard, 'Afternoon', false],
    [thirdCard, 'Evening', true],
  ] as const;
  expect(requests()).toEqual(
    expected.map(([source, title, convertDng]) => ({
      req: expect.objectContaining({
        scan_id: `scan-${source.volume_uuid}`,
        source_root: source.mount_path,
        assignments: [expect.objectContaining({ shoot_name: title, dates: ['2012-12-08'] })],
        convert_coolpix_raw_to_dng: convertDng,
      }),
    })),
  );
  await act(async () => finishes[0](summary));
  await act(async () => finishes[2](summary));
  expect(calls).toContainEqual(['release_import_scan', { scanId: 'scan-one' }]);
  expect(calls).toContainEqual(['release_import_scan', { scanId: 'scan-two' }]);
  expect(calls).toContainEqual(['release_import_scan', { scanId: 'scan-three' }]);
});

it('releases a failed native import and starts the next queued card', async () => {
  const { calls, requests, failures, finishes } = await setupCards([card, secondCard]);
  fireEvent.click(screen.getByText(secondCard.label));
  await nameShoot('Evening');
  await submitShoot(/^Queue/);
  expect(requests()).toHaveLength(1);
  await act(async () => failures[0](new Error('Card removed during preflight')));
  expect(useFeedback.getState().toasts.at(-1)).toMatchObject({
    tone: 'error',
    message: expect.stringContaining('Card removed during preflight'),
  });
  expect(calls).toContainEqual(['release_import_scan', { scanId: 'scan-one' }]);
  expect(requests()).toHaveLength(2);
  expect(requests()[1]).toMatchObject({
    req: { scan_id: 'scan-two', source_root: secondCard.mount_path },
  });
  await act(async () => finishes[1](summary));
  expect(screen.queryByRole('region', { name: 'Import queue' })).toBeNull();
});

it.each([
  { reason: 'disconnected', remaining: [card, secondCard] },
  {
    reason: 'replaced at the same drive letter',
    remaining: [card, secondCard, { ...thirdCard, volume_uuid: 'replacement' }],
  },
])('skips a removed queue entry and a card that was $reason', async ({ remaining }) => {
  const { calls, requests, finishes, changeVolumes } = await setupCards([
    card,
    secondCard,
    thirdCard,
  ]);
  fireEvent.click(screen.getByText(secondCard.label));
  await nameShoot('Afternoon');
  await submitShoot(/^Queue/);
  fireEvent.click(screen.getByText(thirdCard.label));
  await nameShoot('Evening');
  await submitShoot(/^Queue/);
  await act(async () =>
    fireEvent.click(screen.getByRole('button', { name: 'Remove Afternoon from queue' })),
  );
  expect(calls).toContainEqual(['release_import_scan', { scanId: 'scan-two' }]);
  expect(screen.queryByRole('button', { name: 'Remove Afternoon from queue' })).toBeNull();
  expect(screen.getByRole('button', { name: 'Remove Evening from queue' })).toBeTruthy();
  expect(calls.some(([cmd]) => cmd === 'cancel_active_job')).toBe(false);
  changeVolumes(remaining);
  await act(async () => finishes[0](summary));
  await waitFor(() =>
    expect(calls).toContainEqual(['release_import_scan', { scanId: 'scan-three' }]),
  );
  expect(requests()).toHaveLength(1);
});
