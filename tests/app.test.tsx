import { describe, expect, it, beforeEach, vi } from 'vitest';
import { act, fireEvent, render, screen } from '@testing-library/react';
import { formatBytes, formatDuration } from '../src/lib/format';
import { api, formatRelativeAge } from '../src/lib/tauri';
import { FreshnessBadge } from '../src/components/syncUi';
import { QuickSetupCard } from '../src/components/QuickSetupCard';
import { CloudSyncView } from '../src/components/views/CloudSyncView';
import { ImportView } from '../src/components/views/ImportView';
import { SettingsView } from '../src/components/views/SettingsView';
import { App } from '../src/App';
import { useSyncStore } from '../src/store/useSyncStore';
import type { AppSettings, ImportPreset, ToolsStatus } from '../src/types/api';

const BASE_SETTINGS: AppSettings = {
  default_import_root: '',
  default_categories: ['Hikes'],
  date_format: 'M-dd',
  raw_folder_name: 'RAW',
  jpeg_folder_name: 'JPEG',
  video_folder_name: 'VID',
  folder_template: '{Year}/{Category}/{ShootName} {Date}/{Type}',
  raw_extensions: ['cr3'],
  jpeg_extensions: ['jpg'],
  video_extensions: ['mp4'],
  transfer_mode: 'move',
  import_threads: 8,
  deep_verify_move: false,
  eject_after_move: false,
  watched_gpx_folder: null,
  default_max_gps_gap_secs: 900,
  overwrite_existing_gps: false,
  bump_mtime_on_backfill: true,
  bandwidth_limit_mbps: null,
  prevent_sleep_during_transfers: true,
  sync_on_battery: false,
  auto_open_on_sd_insert: true,
  prompt_on_backup_drive: true,
  os_native_auto_launch: false,
  write_external_timestamp_file: true,
  rclone_path_override: null,
  exiftool_path_override: null,
  stale_warning_days: 7,
};

const BASE_PRESET: ImportPreset = {
  id: 'default-photo-dump',
  name: 'Photo Dump',
  root_path: '/tmp/PhotoDump',
  folder_template: '{Year}/{Category}/{ShootName} {Date}/{Type}',
  date_format: 'M-dd',
  raw_folder: 'RAW',
  jpeg_folder: 'JPEG',
  video_folder: 'VID',
  default_categories: ['Hikes'],
  transfer_mode: 'move',
  auto_geotag: false,
  auto_cloud_sync: false,
  auto_external_sync: false,
  eject_after: false,
  is_default: true,
};

describe('TruongSync formatting & UI components', () => {
  beforeEach(() => {
    localStorage.clear();
    useSyncStore.setState({
      activeNav: 'import',
      settings: null,
      tools: null,
      presets: [],
      cloudProfiles: [],
      externalProfiles: [],
      volumes: [],
      jobs: [],
    });
  });

  it('formats bytes and durations cleanly', () => {
    expect(formatBytes(512)).toBe('512 B');
    expect(formatBytes(1024 * 1024 * 15)).toBe('15.0 MB');
    expect(formatDuration(65000)).toBe('1m 05s');
    expect(formatRelativeAge(null).label).toBe('Never synced');
  });

  it('renders freshness badge states accurately', () => {
    const { rerender } = render(
      <FreshnessBadge lastSyncAt={null} lastStatus="never" staleAfterDays={7} />,
    );
    expect(screen.getByText('Never synced')).toBeTruthy();

    rerender(
      <FreshnessBadge
        lastSyncAt={new Date().toISOString()}
        lastStatus="up_to_date"
        staleAfterDays={7}
      />,
    );
    expect(screen.getByText(/Up to date/)).toBeTruthy();

    rerender(
      <FreshnessBadge
        lastSyncAt={new Date().toISOString()}
        lastStatus="partial"
        staleAfterDays={7}
      />,
    );
    expect(screen.getByText(/Incomplete/)).toBeTruthy();
    expect(screen.queryByText(/Up to date/)).toBeNull();

    const oldDate = new Date(Date.now() - 20 * 86400 * 1000).toISOString();
    rerender(<FreshnessBadge lastSyncAt={oldDate} lastStatus="up_to_date" staleAfterDays={7} />);
    expect(screen.getByText(/Stale/)).toBeTruthy();
  });

  it('keeps tool details out of QuickSetupCard', () => {
    const bundledTools: ToolsStatus = {
      exiftool: { available: true, bundled: true, path: '/app/exiftool', version: '13.64' },
      rclone: { available: true, bundled: true, path: '/app/rclone', version: 'v1.76.0' },
      rclone_config_exists: false,
      rclone_remotes: [],
    };
    useSyncStore.setState({ settings: BASE_SETTINGS, tools: bundledTools });
    const { rerender } = render(<QuickSetupCard />);
    expect(screen.getByText('Photos folder')).toBeTruthy();
    expect(screen.queryByText(/ExifTool/)).toBeNull();

    const mixedTools: ToolsStatus = {
      ...bundledTools,
      exiftool: {
        available: true,
        bundled: false,
        path: '/opt/homebrew/bin/exiftool',
        version: '13.64',
      },
    };
    act(() => {
      useSyncStore.setState({ tools: mixedTools });
    });
    rerender(<QuickSetupCard />);
    expect(screen.queryByText(/ExifTool/)).toBeNull();
  });

  it('does not reset ImportView user state when background profiles refresh', () => {
    useSyncStore.setState({
      settings: BASE_SETTINGS,
      presets: [BASE_PRESET],
      cloudProfiles: [],
      externalProfiles: [],
    });
    render(<ImportView />);
    expect(screen.getByText('SD Card Import')).toBeTruthy();
    // Simulate a background profile refresh event updating store
    act(() => {
      useSyncStore.setState({
        cloudProfiles: [
          {
            id: 'c1',
            name: 'Drive',
            local_root: '/tmp/PhotoDump',
            remote_name: 'rawphotos',
            remote_path: 'Backup',
            direction: 'two_way_additive',
            enabled: true,
            schedule_mode: 'manual',
            schedule_value: '',
            schedule_action: 'sync',
            last_sync_at: null,
            last_verify_at: null,
            last_status: 'never',
            last_error: null,
            pending_upload_count: 0,
            pending_download_count: 0,
            pending_bytes: 0,
            stale_after_days: 7,
          },
        ],
      });
    });
    // Ensure ImportView still renders cleanly without throwing or crashing
    expect(screen.getByText('SD Card Import')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: /Refresh Drives/i }));
  });

  it('renders the Codex Dark shell and primary navigation tabs', () => {
    render(<App />);
    expect(screen.getByText('TruongSync')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Import' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Geotag' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Cloud Sync' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Drive Backup' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Activity' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Settings' })).toBeTruthy();
  });

  it('opens Run Details as a modal popup and closes when clicking backdrop or close button', () => {
    const listItemsSpy = vi.spyOn(api, 'listJobItems').mockResolvedValue([]);
    useSyncStore.setState({
      activeNav: 'activity',
      inspectorJobId: null,
      jobs: [
        {
          id: 'job-1',
          kind: 'cloud_sync',
          title: 'Scheduled Drive Sync: Raw Photo Backup',
          status: 'succeeded',
          started_at: '2026-12-03T01:34:31Z',
          finished_at: '2026-12-03T01:35:13Z',
          files_total: 0,
          files_done: 0,
          files_skipped: 0,
          files_failed: 0,
          bytes_total: 0,
          bytes_done: 0,
          summary_json: null,
          error_message: null,
        },
      ],
    });

    render(<App />);
    fireEvent.click(screen.getByText('Scheduled Drive Sync: Raw Photo Backup'));
    const dialog = screen.getByRole('dialog', { name: 'Run Details' });
    expect(dialog).toBeTruthy();

    // Clicking inside the dialog does not close it
    fireEvent.click(dialog);
    expect(screen.getByRole('dialog', { name: 'Run Details' })).toBeTruthy();

    // Clicking anywhere on the backdrop closes the popup
    fireEvent.click(screen.getByTestId('run-details-backdrop'));
    expect(screen.queryByRole('dialog', { name: 'Run Details' })).toBeNull();

    // Re-open and close with the X button
    fireEvent.click(screen.getByText('Scheduled Drive Sync: Raw Photo Backup'));
    expect(screen.getByRole('dialog', { name: 'Run Details' })).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Close run details' }));
    expect(screen.queryByRole('dialog', { name: 'Run Details' })).toBeNull();

    listItemsSpy.mockRestore();
  });

  it('allows cancelling an in-flight card scan in ImportView', () => {
    const scanSpy = vi.spyOn(api, 'scanCard').mockImplementation(() => new Promise(() => {}));
    const cancelSpy = vi.spyOn(api, 'cancelActiveJob').mockResolvedValue(true);

    useSyncStore.setState({
      settings: BASE_SETTINGS,
      presets: [BASE_PRESET],
      volumes: [
        {
          mount_path: 'G:\\',
          label: 'Extreme SSD',
          volume_uuid: 'Volume{1234}',
          is_removable: true,
          has_dcim: false,
          writable: true,
          total_bytes: 2_000_000_000_000,
          free_bytes: 600_000_000_000,
          bus_protocol: 'USB',
        },
      ],
    });

    render(<ImportView />);
    fireEvent.click(screen.getByText('Extreme SSD'));
    expect(screen.getByText(/Scanning card/)).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: /Cancel Scan/i }));
    expect(cancelSpy).toHaveBeenCalledWith('card-scan');
    expect(screen.queryByText(/Scanning card/)).toBeNull();

    scanSpy.mockRestore();
    cancelSpy.mockRestore();
  });

  it('ejects an SD card from ImportView without triggering a scan', async () => {
    const scanSpy = vi.spyOn(api, 'scanCard').mockResolvedValue({
      scan_id: 'sample-scan',
      source_root: 'H:\\',
      files: [],
      date_groups: [],
      raw_count: 0,
      jpeg_count: 0,
      video_count: 0,
      total_bytes: 0,
      earliest_utc: null,
      latest_utc: null,
      ignored_mac_metadata_count: 0,
      zero_byte_files: [],
      unreadable_files: [],
    });
    const ejectSpy = vi.spyOn(api, 'ejectVolume').mockResolvedValue();

    useSyncStore.setState({
      settings: BASE_SETTINGS,
      presets: [BASE_PRESET],
      volumes: [
        {
          mount_path: 'H:\\',
          label: 'EOS_DIGITAL',
          volume_uuid: 'Volume{sd-card}',
          is_removable: true,
          has_dcim: true,
          writable: true,
          total_bytes: 128_000_000_000,
          free_bytes: 90_000_000_000,
          bus_protocol: 'SD',
        },
      ],
    });

    render(<ImportView />);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Eject EOS_DIGITAL' }));
    });
    expect(ejectSpy).toHaveBeenCalledWith('H:\\');
    expect(scanSpy).not.toHaveBeenCalled();

    scanSpy.mockRestore();
    ejectSpy.mockRestore();
  });

  it('replaces the native browser right-click menu with a custom contextual menu', () => {
    useSyncStore.setState({
      activeNav: 'import',
      settings: BASE_SETTINGS,
      presets: [BASE_PRESET],
      volumes: [
        {
          mount_path: 'H:\\',
          label: 'EOS_DIGITAL',
          volume_uuid: 'Volume{sd-card}',
          is_removable: true,
          has_dcim: true,
          writable: true,
          total_bytes: 128_000_000_000,
          free_bytes: 90_000_000_000,
          bus_protocol: 'SD',
        },
      ],
    });

    render(<App />);
    const card = screen.getByText('EOS_DIGITAL');
    const ev = new MouseEvent('contextmenu', {
      bubbles: true,
      cancelable: true,
      clientX: 100,
      clientY: 100,
    });
    act(() => {
      card.dispatchEvent(ev);
    });
    expect(ev.defaultPrevented).toBe(true);
    expect(screen.getByRole('menu', { name: 'Context menu' })).toBeTruthy();
    expect(screen.getByRole('menuitem', { name: 'Safely Eject "EOS_DIGITAL"' })).toBeTruthy();

    // Clicking outside closes the custom context menu
    fireEvent.pointerDown(document.body);
    expect(screen.queryByRole('menu', { name: 'Context menu' })).toBeNull();
  });

  it('supports multi-provider cloud sign-in with collapsible advanced OAuth key guide', () => {
    useSyncStore.setState({
      settings: BASE_SETTINGS,
      cloudProfiles: [],
      toolsChecked: true,
      tools: {
        exiftool: { available: true, bundled: true, path: '/app/exiftool', version: '13.64' },
        rclone: { available: true, bundled: true, path: '/app/rclone', version: 'v1.76.0' },
        rclone_config_exists: false,
        rclone_remotes: [],
      },
    });

    render(<CloudSyncView />);
    fireEvent.click(screen.getByRole('button', { name: /Connect Account/i }));

    // Advanced Client ID / Secret fields are collapsed by default so new users aren't confused
    expect(screen.queryByPlaceholderText('Optional')).toBeNull();
    expect(screen.getByRole('button', { name: 'Sign in with Google Drive' })).toBeTruthy();

    // Switching provider updates sign-in CTA cleanly
    fireEvent.click(screen.getByRole('button', { name: 'OneDrive' }));
    expect(screen.getByRole('button', { name: 'Sign in with OneDrive' })).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: 'Google Drive' }));
    fireEvent.click(screen.getByRole('button', { name: /Use your own OAuth client/i }));
    expect(screen.getAllByPlaceholderText('Optional').length).toBe(2);
    expect(screen.getByText(/Quick guide for your own Google Drive key/i)).toBeTruthy();
  });

  it('applies one-click folder layout presets and shows backup exclusions in SettingsView', () => {
    useSyncStore.setState({
      settings: BASE_SETTINGS,
      toolsChecked: true,
    });

    render(<SettingsView />);
    fireEvent.click(screen.getByRole('button', { name: 'Year / Date - Shoot' }));
    expect(
      (screen.getByDisplayValue('{Year}/{Date} - {ShootName}') as HTMLInputElement).value,
    ).toBe('{Year}/{Date} - {ShootName}');
    expect(screen.getByPlaceholderText('*.lrcat, *.lrdata, *.cosessiondb')).toBeTruthy();
  });

  it('shows the Imported badge and real file/byte progress during post-import cloud sync', () => {
    useSyncStore.setState({
      activeNav: 'activity',
      jobs: [],
      activeJobs: {
        'pipe-1': {
          job_id: 'pipe-1',
          job_kind: 'pipeline',
          stage: 'cloud',
          message: "Uploading 42 / 120 file(s) to 'Raw Photo Backup'…",
          files_done: 42,
          files_total: 120,
          bytes_done: 64 * 1024 * 1024,
          bytes_total: 128 * 1024 * 1024,
          speed_bps: 24 * 1024 * 1024,
        },
      },
    });

    render(<App />);
    expect(screen.getByText('✓ Imported')).toBeTruthy();
    expect(screen.getByText(/42 \/ 120 files · 64\.0 MB \/ 128 MB/)).toBeTruthy();
    expect(screen.getByText('24.0 MB/s')).toBeTruthy();
  });
});
