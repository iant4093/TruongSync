import { describe, expect, it, beforeEach, afterEach, vi } from 'vitest';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { api, formatBytes, formatDurationMs, formatRelativeAge } from '../src/lib/tauri';
import { FreshnessBadge } from '../src/components/ui';
import { QuickSetupCard } from '../src/components/QuickSetupCard';
import { CloudSyncView } from '../src/components/views/CloudSyncView';
import { ImportView } from '../src/components/views/ImportView';
import { SettingsView } from '../src/components/views/SettingsView';
import { App } from '../src/App';
import { useSyncStore } from '../src/store/useSyncStore';
import { useFeedback } from '../src/store/feedback';
import { ContextMenuHost } from '../src/components/ContextMenuHost';
import type {
  AppSettings,
  CardScanResult,
  ImportPreset,
  PipelineSummary,
  PreflightReport,
  ToolsStatus,
} from '../src/types/api';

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
  backup_exclude_patterns: ['*.sentinel'],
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
    useFeedback.getState().clearAll();
    useFeedback.setState({ toasts: [], confirm: null });
    // Full reset from initial state: partial field resets leak activeJobs /
    // toolsChecked / loaded flags into later tests (order dependence).
    useSyncStore.setState(useSyncStore.getInitialState());
  });

  afterEach(() => {
    vi.restoreAllMocks();
    // Remove the clipboard stub installed by the context-menu test.
    delete (navigator as unknown as { clipboard?: unknown }).clipboard;
  });

  it('formats bytes and durations cleanly', () => {
    expect(formatBytes(512)).toBe('512 B');
    expect(formatBytes(1024 * 1024 * 15)).toBe('15.0 MB');
    expect(formatDurationMs(65000)).toBe('1m 5s');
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

    const oldDate = new Date(Date.now() - 20 * 86400 * 1000).toISOString();
    rerender(<FreshnessBadge lastSyncAt={oldDate} lastStatus="up_to_date" staleAfterDays={7} />);
    expect(screen.getByText(/Stale/)).toBeTruthy();
  });

  it('distinguishes bundled vs system tools in QuickSetupCard', () => {
    const bundledTools: ToolsStatus = {
      exiftool: { available: true, bundled: true, path: '/app/exiftool', version: '13.64' },
      rclone: { available: true, bundled: true, path: '/app/rclone', version: 'v1.76.0' },
      rclone_config_exists: false,
      rclone_remotes: [],
      remotes_error: null,
    };
    useSyncStore.setState({ settings: BASE_SETTINGS, tools: bundledTools });
    const { rerender } = render(<QuickSetupCard />);
    expect(screen.getByText('All tools bundled (ExifTool + rclone)')).toBeTruthy();

    const mixedTools: ToolsStatus = {
      ...bundledTools,
      exiftool: { available: true, bundled: false, path: '/opt/homebrew/bin/exiftool', version: '13.64' },
    };
    act(() => {
      useSyncStore.setState({ tools: mixedTools });
    });
    rerender(<QuickSetupCard />);
    expect(screen.getByText('Tools ready (System ExifTool + Bundled rclone)')).toBeTruthy();
  });

  it('does not reset ImportView user state when background profiles refresh', async () => {
    const scanSpy = vi
      .spyOn(api, 'scanCard')
      .mockResolvedValue(scanResult([{ date: '2026-11-01', raw: 1 }]));
    useSyncStore.setState({
      settings: BASE_SETTINGS,
      presets: [BASE_PRESET],
      cloudProfiles: [],
      externalProfiles: [],
    });
    render(<ImportView />);
    expect(screen.getByText('SD Card Import')).toBeTruthy();
    act(() => {
      useSyncStore.getState().enqueuePendingAutoImportPath('/card');
    });
    // Create DISTINCTIVE local user state first (typed shoot name): a mere
    // static-header assertion passes even if the view remounts/resets.
    const shootInput = await screen.findByPlaceholderText('e.g., Weekend Shoot');
    fireEvent.change(shootInput, { target: { value: 'My Distinct Shoot' } });
    scanSpy.mockRestore();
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
    // The distinctive typed value must survive the refresh untouched.
    expect(screen.getByText('SD Card Import')).toBeTruthy();
    expect(
      (screen.getByPlaceholderText('e.g., Weekend Shoot') as HTMLInputElement).value,
    ).toBe('My Distinct Shoot');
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
    expect(screen.getByText(/Scanning card and reading photo dates/)).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: /Cancel Scan/i }));
    expect(cancelSpy).toHaveBeenCalledWith('card-scan');
    expect(screen.queryByText(/Scanning card and reading photo dates/)).toBeNull();

    scanSpy.mockRestore();
    cancelSpy.mockRestore();
  });

  it('ejects an SD card from ImportView without triggering a scan', async () => {
    const scanSpy = vi.spyOn(api, 'scanCard').mockResolvedValue({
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
      symlink_warnings: [],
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
    const ev = new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 100, clientY: 100 });
    act(() => {
      card.dispatchEvent(ev);
    });
    expect(ev.defaultPrevented).toBe(true);
    expect(screen.getByRole('menu', { name: 'Context menu' })).toBeTruthy();
    expect(screen.getByRole('menuitem', { name: 'Safely Eject "EOS_DIGITAL"' })).toBeTruthy();

    // Clicking outside closes the custom context menu
    fireEvent.mouseDown(document.body);
    expect(screen.queryByRole('menu', { name: 'Context menu' })).toBeNull();
  });

  it('supports multi-provider cloud sign-in with collapsible advanced OAuth key guide', async () => {
    const connectSpy = vi
      .spyOn(api, 'connectGoogleDrive')
      .mockResolvedValue(['onedrive']);
    useSyncStore.setState({
      settings: BASE_SETTINGS,
      cloudProfiles: [],
      toolsChecked: true,
      tools: {
        exiftool: { available: true, bundled: true, path: '/app/exiftool', version: '13.64' },
        rclone: { available: true, bundled: true, path: '/app/rclone', version: 'v1.76.0' },
        rclone_config_exists: false,
        rclone_remotes: [],
        remotes_error: null,
      },
    });

    render(<CloudSyncView />);
    fireEvent.click(screen.getByRole('button', { name: /Connect Cloud Account/i }));

    // Advanced Client ID / Secret fields are collapsed by default so new users aren't confused
    expect(screen.queryByPlaceholderText('Leave blank for built-in sign-in')).toBeNull();
    expect(screen.getByRole('button', { name: 'Sign in with Google Drive' })).toBeTruthy();

    // Switching provider updates sign-in CTA cleanly
    fireEvent.click(screen.getByRole('button', { name: 'OneDrive' }));
    expect(screen.getByRole('button', { name: 'Sign in with OneDrive' })).toBeTruthy();

    // Actually exercise sign-in: the provider/remote/blank-credentials wiring
    // must reach the API (a hardcoded 'drive' would fail this).
    fireEvent.click(screen.getByRole('button', { name: 'Sign in with OneDrive' }));
    await waitFor(() => expect(connectSpy).toHaveBeenCalledTimes(1));
    expect(connectSpy.mock.calls[0][0]).toBe('onedrive');
    expect(connectSpy.mock.calls[0][1]).toBe('');
    expect(connectSpy.mock.calls[0][2]).toBe('');
    expect(connectSpy.mock.calls[0][3]).toBe('onedrive');

    // Successful sign-in closes the panel; reopen for the provider-guide flow.
    fireEvent.click(screen.getByRole('button', { name: /Connect Cloud Account/i }));
    fireEvent.click(screen.getByRole('button', { name: 'Google Drive' }));
    fireEvent.click(screen.getByRole('button', { name: /Advanced: Use your own OAuth Client ID/i }));
    expect(screen.getAllByPlaceholderText('Leave blank for built-in sign-in').length).toBe(2);
    expect(screen.getByText(/Quick guide for your own Google Drive key/i)).toBeTruthy();
  });

  it('applies one-click folder layout presets and shows backup exclusions in SettingsView', () => {
    useSyncStore.setState({
      settings: BASE_SETTINGS,
      toolsChecked: true,
    });

    render(<SettingsView />);
    fireEvent.click(screen.getByRole('button', { name: 'Year / Date - Shoot' }));
    expect((screen.getByDisplayValue('{Year}/{Date} - {ShootName}') as HTMLInputElement).value).toBe(
      '{Year}/{Date} - {ShootName}',
    );
    // The exclusions input must SHOW the settings value (not just carry a
    // static placeholder): BASE_SETTINGS sentinel must round-trip to value.
    const excludesInput = screen.getByPlaceholderText(
      '*.lrcat, *.lrdata, *.cosessiondb',
    ) as HTMLInputElement;
    expect(excludesInput.value).toContain('*.sentinel');
  });

  it('shows SD Import Complete badge and real file/byte progress during post-import cloud sync', () => {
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
    expect(screen.getByText('✓ SD Import Complete')).toBeTruthy();
    expect(screen.getByText(/42 \/ 120 files · 64\.0 MB \/ 128 MB/)).toBeTruthy();
    expect(screen.getByText('24.0 MB/s')).toBeTruthy();
  });

  it('context menu Copy/Cut act on the LIVE selection made while the menu is open', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', {
      value: { writeText, readText: vi.fn().mockResolvedValue('') },
      configurable: true,
    });
    render(
      <>
        <input data-testid="ctx-input" defaultValue="hello world" />
        <ContextMenuHost />
      </>,
    );
    const input = screen.getByTestId('ctx-input') as HTMLInputElement;
    input.setSelectionRange(6, 11); // "world" selected at open time
    fireEvent.contextMenu(input);
    expect(screen.getByRole('menuitem', { name: 'Copy' })).toBeTruthy();
    // Selection changes while the menu is open: actions must use the live one.
    input.setSelectionRange(0, 5);
    fireEvent.click(screen.getByRole('menuitem', { name: 'Copy' }));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith('hello'));

    input.setSelectionRange(0, 5);
    fireEvent.contextMenu(input);
    fireEvent.click(screen.getByRole('menuitem', { name: 'Cut' }));
    await waitFor(() => expect(input.value).toBe(' world'));
    expect(writeText).toHaveBeenLastCalledWith('hello');
  });

  const scanResult = (groups: Array<{ date: string; raw: number }>): CardScanResult => ({
    source_root: '/card',
    files: [],
    date_groups: groups.map((g) => ({
      date: g.date,
      raw_count: g.raw,
      jpeg_count: 0,
      video_count: 0,
      total_bytes: g.raw * 100,
    })),
    raw_count: groups.reduce((a, g) => a + g.raw, 0),
    jpeg_count: 0,
    video_count: 0,
    total_bytes: groups.reduce((a, g) => a + g.raw * 100, 0),
    earliest_utc: null,
    latest_utc: null,
    ignored_mac_metadata_count: 0,
    zero_byte_files: [],
    unreadable_files: [],
    symlink_warnings: [],
    coolpix_raw_count: 0,
  });
  const preflightOk: PreflightReport = {
    source_readable: true,
    source_writable: true,
    dest_free_bytes: 1_000_000_000,
    required_bytes: 100,
    safety_buffer_bytes: 0,
    space_ok: true,
    zero_byte_files: [],
    unreadable_files: [],
    warnings: [],
    blockers: [],
  };

  it('copy-mode import reruns preflight via nonce and banner clears on input edit', async () => {
    const scanSpy = vi.spyOn(api, 'scanCard').mockResolvedValue(scanResult([{ date: '2026-11-01', raw: 1 }]));
    const preflightSpy = vi.spyOn(api, 'preflightImport').mockResolvedValue(preflightOk);
    const pipelineSummary: PipelineSummary = {
      job_id: 'j1',
      import: {
        files_total: 1,
        files_moved: 1,
        files_skipped: 0,
        files_failed: 0,
        bytes_transferred: 100,
        duration_ms: 5,
        shoot_roots: [],
        dest_photo_paths: [],
        skipped_duplicate_photo_paths: [],
        failures: [],
        warnings: [],
      },
      geotag: null,
      cloud_synced_profiles: 0,
      external_synced_profiles: 0,
      ejected: false,
      cancelled: false,
      stage_errors: 0,
      notes: [],
    };
    const pipelineSpy = vi.spyOn(api, 'runImportPipeline').mockResolvedValue(pipelineSummary);
    useSyncStore.setState({
      settings: BASE_SETTINGS,
      presets: [{ ...BASE_PRESET, transfer_mode: 'copy' }],
      cloudProfiles: [],
      externalProfiles: [],
      volumes: [],
    });

    render(<ImportView />);
    act(() => {
      useSyncStore.getState().enqueuePendingAutoImportPath('/card');
    });
    const shootInput = await screen.findByPlaceholderText('e.g., Weekend Shoot');
    await waitFor(() => expect(preflightSpy.mock.calls.length).toBeGreaterThanOrEqual(1));
    fireEvent.change(shootInput, { target: { value: 'My Shoot' } });

    const importBtn = await screen.findByRole('button', { name: /Copy 1 Files/ });
    await waitFor(() => expect((importBtn as HTMLButtonElement).disabled).toBe(false));
    const preflightBefore = preflightSpy.mock.calls.length;
    fireEvent.click(importBtn);
    // Baseline-relative: the copy-mode nonce rerun must INCREASE the count
    // past its pre-click value (an absolute ≥2 can pass before the click).
    await waitFor(() =>
      expect(preflightSpy.mock.calls.length).toBeGreaterThan(preflightBefore),
    );
    expect(pipelineSpy).toHaveBeenCalledTimes(1);
    expect(pipelineSpy.mock.calls[0][0]).toMatchObject({
      source_root: '/card',
      dest_root: BASE_PRESET.root_path,
      is_move: false,
    });
    expect(pipelineSpy.mock.calls[0][0].assignments).toEqual(
      expect.arrayContaining([
        expect.objectContaining({ shoot_name: 'My Shoot' }),
      ]),
    );
    expect(await screen.findByText(/Import finished/)).toBeTruthy();

    // Editing naming inputs invalidates the stale summary banner.
    fireEvent.change(shootInput, { target: { value: 'Changed Shoot' } });
    await waitFor(() => expect(screen.queryByText(/Import finished/)).toBeNull());
    scanSpy.mockRestore();
    preflightSpy.mockRestore();
    pipelineSpy.mockRestore();
  });

  it('same-source rescan preserves an excluded date row', async () => {
    const scanSpy = vi
      .spyOn(api, 'scanCard')
      .mockResolvedValueOnce(
        scanResult([
          { date: '2026-11-01', raw: 1 },
          { date: '2026-11-02', raw: 1 },
        ]),
      )
      // Second scan adds a THIRD date: distinguishable in the DOM, so the
      // assertion below proves the rescan RENDERED (not merely invoked).
      .mockResolvedValueOnce(
        scanResult([
          { date: '2026-11-01', raw: 1 },
          { date: '2026-11-02', raw: 1 },
          { date: '2026-11-03', raw: 1 },
        ]),
      );
    vi.spyOn(api, 'preflightImport').mockResolvedValue(preflightOk);
    useSyncStore.setState({
      settings: BASE_SETTINGS,
      presets: [BASE_PRESET],
      cloudProfiles: [],
      externalProfiles: [],
      volumes: [],
    });

    render(<ImportView />);
    act(() => {
      useSyncStore.getState().enqueuePendingAutoImportPath('/card');
    });
    await screen.findAllByPlaceholderText('Shoot name for this date');
    // Exclude the first date.
    const label = screen.getByText('2026-11-01').closest('label') as HTMLLabelElement;
    const checkbox = label.querySelector('input[type="checkbox"]') as HTMLInputElement;
    fireEvent.click(checkbox);
    expect(screen.getAllByPlaceholderText('Shoot name for this date')).toHaveLength(1);

    // Rescan the SAME source: exclusion must survive (lastGoodSource). The
    // second scan adds a date, so waiting for 2 included rows proves the
    // rescan rendered before asserting.
    act(() => {
      useSyncStore.getState().enqueuePendingAutoImportPath('/card');
    });
    await waitFor(() =>
      expect(screen.getAllByPlaceholderText('Shoot name for this date')).toHaveLength(2),
    );
    expect(scanSpy.mock.calls.length).toBeGreaterThanOrEqual(2);
    expect(screen.getByText('2026-11-01')).toBeTruthy();
    scanSpy.mockRestore();
  });
});
