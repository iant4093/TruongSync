import { afterEach, expect, it, vi } from 'vitest';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { emit } from '@tauri-apps/api/event';
import { GeotagView } from '../src/components/views/GeotagView';
import { TrayApp } from '../src/tray/TrayApp';
import { useSyncStore } from '../src/store/useSyncStore';
import { useFeedback } from '../src/store/feedback';
import { mockCommands, resetTauriMock } from './tauriMock';

vi.mock('../src/components/GpxMapPreview', () => ({ GpxMapPreview: () => null }));
afterEach(resetTauriMock);
afterEach(() => useFeedback.getState().clearAll());

it('discards the previous GPS plan if the same GPX file now fails to parse', async () => {
  let valid = true;
  const calls = mockCommands({
    'plugin:dialog|open': () => ['D:\\tour.gpx'],
    get_settings: () => ({ default_max_gps_gap_secs: 900 }),
    check_tools: () => ({ exiftool: { available: true } }),
    preview_geotag: () => {
      if (!valid) throw new Error('GPX XML parse error');
      return {
        items: [
          {
            path: 'D:\\Trip\\a.JPG',
            filename: 'a.JPG',
            media_kind: 'jpeg',
            status: 'matched',
            lat: 45,
            lon: 90,
            capture_time_utc: '2026-10-10T17:30:00Z',
          },
        ],
        matched_count: 1,
        skipped_video_count: 0,
        out_of_range_count: 0,
        preview_lines: [],
      };
    },
  });
  await Promise.all([
    useSyncStore.getState().refreshSettings(),
    useSyncStore.getState().refreshTools(),
  ]);
  render(<GeotagView />);
  fireEvent.change(screen.getByPlaceholderText(/Choose any shoot folder/), {
    target: { value: 'D:\\Trip' },
  });
  fireEvent.click(screen.getByRole('button', { name: /^Choose/ }));
  const preview = screen.getByRole('button', { name: /Preview on Map/ }) as HTMLButtonElement;
  await waitFor(() => expect(preview.disabled).toBe(false));
  fireEvent.click(preview);
  expect(await screen.findByRole('button', { name: /Save GPS to 1 Photos/ })).toBeTruthy();
  valid = false;
  fireEvent.click(preview);
  await waitFor(() => expect(useFeedback.getState().toasts.at(-1)?.tone).toBe('error'));
  expect(screen.queryByRole('button', { name: /Save GPS/ })).toBeNull();
  expect(calls.some(([cmd]) => cmd === 'run_geotag')).toBe(false);
});

it('shows a new job and its cancel button in the open tray without polling on every file', async () => {
  const job = {
    id: 'bg1',
    title: 'Scheduled Cloud Backup',
    kind: 'cloud_sync',
    status: 'running',
    files_done: 0,
    files_total: 0,
  };
  let running = false;
  const calls = mockCommands({
    list_jobs: () => (running ? [job] : []),
    list_volumes: () => [],
    list_cloud_profiles: () => [
      { id: 'x', name: 'Test', enabled: true, pending_upload_count: 0, pending_download_count: 0 },
    ],
    sync_all_cloud_now: () => {
      running = true;
    },
  });
  render(<TrayApp />);
  const sync = screen.getByRole('button', { name: /Sync Now/ }) as HTMLButtonElement;
  await waitFor(() => expect(sync.disabled).toBe(false));
  await act(async () => fireEvent.click(sync));
  const progress = {
    job_kind: 'cloud',
    job_id: job.id,
    stage: 'cloud',
    message: 'Uploading',
    files_done: 3,
    files_total: 5,
    bytes_done: 30,
    bytes_total: 50,
    speed_bps: 1,
  };
  await act(async () => emit('job-progress', progress));
  expect(await screen.findByText('3 of 5')).toBeTruthy();
  expect(screen.getByRole('button', { name: /Cancel Scheduled Cloud Backup/ })).toBeTruthy();
  expect(sync.disabled).toBe(true);
  const reads = () => calls.filter(([cmd]) => cmd === 'list_jobs').length;
  const before = reads();
  await act(async () => emit('job-progress', { ...progress, files_done: 4 }));
  expect(screen.getByText('4 of 5')).toBeTruthy();
  expect(reads()).toBe(before);
  running = false;
  await act(async () => emit('jobs-updated', job.id));
  expect(await screen.findByText('Nothing running')).toBeTruthy();
  expect(sync.disabled).toBe(false);
});
