import React, { useEffect, useRef, useState } from 'react';
import { enable as enableAutostart, disable as disableAutostart, isEnabled as isAutostartEnabled } from '@tauri-apps/plugin-autostart';
import { Download, ExternalLink, FolderOpen, RefreshCw, Save } from 'lucide-react';
import { api, formatBytes, isTauri, openExternalUrl, pickDirectory } from '../../lib/tauri';
import { notifyError, notifySuccess } from '../../store/feedback';
import { useSyncStore } from '../../store/useSyncStore';
import type { AppSettings } from '../../types/api';
import { Badge, SectionTitle, ToggleRow, ViewHeader } from '../ui';

const RELEASES_URL = 'https://github.com/iant4093/TruongSync/releases';

const FOLDER_TEMPLATE_PRESETS = [
  {
    label: 'Year / Date - Shoot',
    template: '{Year}/{Date} - {ShootName}',
    dateFormat: 'yyyy-MM-dd',
  },
  {
    label: 'Year / Month / Shoot',
    template: '{Year}/{Month} - {MonthName}/{Date} {ShootName}',
    dateFormat: 'yyyy-MM-dd',
  },
  {
    label: 'Category & Media Type',
    template: '{Year}/{Category}/{ShootName} {Date}/{Type}',
    dateFormat: 'M-dd',
  },
  {
    label: 'Camera & Date',
    template: '{Year}/{Camera}/{Date} - {ShootName}/{Type}',
    dateFormat: 'yyyy-MM-dd',
  },
  {
    label: 'Flat by Date',
    template: '{Date}/{Type}',
    dateFormat: 'yyyy-MM-dd',
  },
] as const;

// Keep in sync with truongsync-db::models::default_backup_exclude_patterns.
const DEFAULT_EXCLUDES = [
  '*.lrcat',
  '*.lrcat-wal',
  '*.lrcat-shm',
  '*.lrcat.lock',
  '*.lrcat-journal',
  '*.lrdata',
  '*.cosessiondb',
  '*.cosessiondb-wal',
  '*.cosessiondb-shm',
  '*.cosessiondb-journal',
  '*.cocatalogdb',
  '*.cocatalogdb-wal',
  '*.cocatalogdb-shm',
  '*.cocatalogdb-journal',
];

// Mirror of the backend date-pattern renderer (format_date_pattern) run
// against a fixed sample date: true when the pattern RENDERS empty (only
// empty/whitespace quoted literals and separators — a quoted literal like
// '--' or 'yyyy' DOES render text and must be accepted, unlike a naive
// strip-quoted-content check).
function dateFormatRendersEmpty(fmt: string): boolean {
  let out = '';
  for (let i = 0; i < fmt.length; ) {
    const rest = fmt.slice(i);
    if (rest.startsWith("'")) {
      const end = rest.indexOf("'", 1);
      if (end > 0) {
        out += rest.slice(1, end);
        i += end + 1;
        continue;
      }
    }
    if (rest.startsWith('yyyy') || rest.startsWith('YYYY')) {
      out += '2026';
      i += 4;
    } else if (rest.startsWith('MMMM')) {
      out += 'April';
      i += 4;
    } else if (rest.startsWith('MMM')) {
      out += 'Apr';
      i += 3;
    } else if (rest.startsWith('yy') || rest.startsWith('YY')) {
      out += '26';
      i += 2;
    } else if (rest.startsWith('MM')) {
      out += '04';
      i += 2;
    } else if (rest.startsWith('dd') || rest.startsWith('DD')) {
      out += '15';
      i += 2;
    } else if (rest.startsWith('M')) {
      out += '4';
      i += 1;
    } else if (rest.startsWith('d') || rest.startsWith('D')) {
      out += '15';
      i += 1;
    } else {
      out += rest[0];
      i += 1;
    }
  }
  return out.trim() === '';
}

export const SettingsView: React.FC = () => {
  const settings = useSyncStore((s) => s.settings);
  const bootstrap = useSyncStore((s) => s.bootstrap);
  const tools = useSyncStore((s) => s.tools);
  const toolsError = useSyncStore((s) => s.toolsError);
  const init = useSyncStore((s) => s.init);
  const toolsReady = useSyncStore((s) => s.toolsChecked || s.tools !== null);
  const refreshSettings = useSyncStore((s) => s.refreshSettings);
  const refreshTools = useSyncStore((s) => s.refreshTools);
  const refreshProfiles = useSyncStore((s) => s.refreshProfiles);
  const checkingUpdates = useSyncStore((s) => s.checkingUpdates);
  const updateStatus = useSyncStore((s) => s.updateStatus);
  const installingUpdate = useSyncStore((s) => s.installingUpdate);
  const updateProgress = useSyncStore((s) => s.updateProgress);
  const checkForUpdates = useSyncStore((s) => s.checkForUpdates);
  const installUpdate = useSyncStore((s) => s.installUpdate);

  const [draft, setDraft] = useState<AppSettings | null>(settings);
  const [categoriesText, setCategoriesText] = useState('');
  const [excludesText, setExcludesText] = useState('');
  const [bandwidthText, setBandwidthText] = useState('');
  const [threadsText, setThreadsText] = useState('8');
  const [staleDaysText, setStaleDaysText] = useState('7');
  const [autostart, setAutostart] = useState(false);
  const [autostartKnown, setAutostartKnown] = useState(false);
  const [autostartBusy, setAutostartBusy] = useState(false);
  const [osAutoLaunchBusy, setOsAutoLaunchBusy] = useState(false);
  const [saving, setSaving] = useState(false);
  const dirtyRef = useRef(false);
  const dirtyFieldsRef = useRef<Set<keyof AppSettings>>(new Set());

  // Per-field dirty DERIVED against the loaded baseline: restoring the
  // original value unmarks the field (set-only dirty permanently pinned
  // external merges out and lost concurrent edits at save).
  const markFieldDirty = (key: keyof AppSettings, isBaselineValue: boolean) => {
    if (isBaselineValue) dirtyFieldsRef.current.delete(key);
    else dirtyFieldsRef.current.add(key);
    dirtyRef.current = dirtyFieldsRef.current.size > 0;
  };

  const updateDraft = (patch: Partial<AppSettings>) => {
    for (const k of Object.keys(patch) as Array<keyof AppSettings>) {
      const baseline = settings ? settings[k] : undefined;
      const equal =
        baseline !== undefined &&
        JSON.stringify(baseline) === JSON.stringify(patch[k]);
      markFieldDirty(k, equal);
    }
    setDraft((prev) => (prev ? { ...prev, ...patch } : prev));
  };

  useEffect(() => {
    if (!settings) return;
    if (!dirtyRef.current || !draft) {
      dirtyFieldsRef.current.clear();
      setDraft(settings);
      setCategoriesText(settings.default_categories.join(', '));
      setExcludesText((settings.backup_exclude_patterns ?? DEFAULT_EXCLUDES).join(', '));
      setBandwidthText(settings.bandwidth_limit_mbps != null ? String(settings.bandwidth_limit_mbps) : '');
      setThreadsText(String(settings.import_threads));
      setStaleDaysText(String(settings.stale_warning_days));
      return;
    }
    // Even if user has unsaved edits in Settings, merge ALL non-dirty
    // external updates field-by-field (QuickSetup root/GPX, OS toggle…).
    setDraft((prev) => {
      if (!prev) return settings;
      const merged: AppSettings = { ...prev };
      let changed = false;
      for (const k of Object.keys(settings) as Array<keyof AppSettings>) {
        if (!dirtyFieldsRef.current.has(k) && prev[k] !== settings[k]) {
          (merged as unknown as Record<string, unknown>)[k] = settings[k];
          changed = true;
        }
      }
      return changed ? merged : prev;
    });
    // Refresh non-dirty text mirrors from the new baseline too.
    if (!dirtyFieldsRef.current.has('default_categories')) {
      setCategoriesText(settings.default_categories.join(', '));
    }
    if (!dirtyFieldsRef.current.has('backup_exclude_patterns')) {
      setExcludesText((settings.backup_exclude_patterns ?? DEFAULT_EXCLUDES).join(', '));
    }
    if (!dirtyFieldsRef.current.has('bandwidth_limit_mbps')) {
      setBandwidthText(settings.bandwidth_limit_mbps != null ? String(settings.bandwidth_limit_mbps) : '');
    }
    if (!dirtyFieldsRef.current.has('import_threads')) {
      setThreadsText(String(settings.import_threads));
    }
    if (!dirtyFieldsRef.current.has('stale_warning_days')) {
      setStaleDaysText(String(settings.stale_warning_days));
    }
  }, [settings]);

  const loadAutostart = async () => {
    if (!isTauri()) {
      // No autostart surface outside the desktop app: keep the toggle
      // disabled-unknown instead of falsely known/off.
      setAutostartKnown(false);
      return;
    }
    try {
      const v = await isAutostartEnabled();
      setAutostart(v);
      setAutostartKnown(true);
    } catch (err) {
      // Stay unknown: the Retry button re-runs this (one-shot effect would
      // otherwise strand the toggle disabled forever).
      notifyError(err, 'Could not read launch-at-login state');
    }
  };

  useEffect(() => {
    void loadAutostart();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  if (!draft) {
    return (
      <div className="settings-view muted">
        Loading settings…{' '}
        <button type="button" className="button" onClick={() => void init()}>
          Retry
        </button>
      </div>
    );
  }

  const handleSave = async () => {
    if (saving || osAutoLaunchBusy) return;
    // Mirror backend functional-blank predicates (save_settings) so invalid
    // values fail locally instead of at IPC: template of only separators,
    // date format rendering empty (quoted literals only), type-folder names
    // of only dots/slashes/spaces or containing separators.
    if (draft.folder_template.split(/[\\/]/).every((s) => !s.trim())) {
      notifyError('Folder template cannot be empty.');
      return;
    }
    if (dateFormatRendersEmpty(draft.date_format)) {
      notifyError('Date format cannot be empty.');
      return;
    }
    // Blank = every character is '.', '/', '\', or whitespace (plus the
    // separate separator rejection for names that do contain real text).
    const typeFolderBad = (v: string) =>
      v.includes('/') || v.includes('\\') || !/[^.\s/\\]/.test(v);
    if (
      typeFolderBad(draft.raw_folder_name) ||
      typeFolderBad(draft.jpeg_folder_name) ||
      typeFolderBad(draft.video_folder_name)
    ) {
      notifyError('RAW, JPEG, and Video subfolder names cannot be empty, dots-only, or contain path separators.');
      return;
    }

    let bw: number | null = null;
    if (bandwidthText.trim() !== '') {
      const parsed = Number(bandwidthText.trim());
      if (!Number.isFinite(parsed) || parsed < 0 || parsed > 10000) {
        notifyError('Bandwidth limit must be between 0 and 10000 MB/s (or empty for unlimited).');
        return;
      }
      bw = parsed === 0 ? null : parsed;
    }

    const threads = Number(threadsText.trim());
    if (!Number.isInteger(threads) || threads < 1 || threads > 16) {
      notifyError('Parallel import threads must be a whole number between 1 and 16.');
      return;
    }

    const staleDays = Number(staleDaysText.trim());
    if (!Number.isInteger(staleDays) || staleDays < 1 || staleDays > 3650) {
      notifyError('Freshness stale warning days must be a whole number between 1 and 3650.');
      return;
    }

    setSaving(true);
    try {
      const next: AppSettings = {
        ...draft,
        folder_template: draft.folder_template.trim(),
        date_format: draft.date_format.trim(),
        raw_folder_name: draft.raw_folder_name.trim(),
        jpeg_folder_name: draft.jpeg_folder_name.trim(),
        video_folder_name: draft.video_folder_name.trim(),
        bandwidth_limit_mbps: bw,
        import_threads: threads,
        stale_warning_days: staleDays,
        watched_gpx_folder: draft.watched_gpx_folder?.trim() || null,
        exiftool_path_override: draft.exiftool_path_override?.trim() || null,
        rclone_path_override: draft.rclone_path_override?.trim() || null,
        default_categories: categoriesText
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean),
        backup_exclude_patterns: excludesText
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean),
      };
      const dirtyAtStart = new Set(dirtyFieldsRef.current);
      await api.saveSettings(next);
      const refreshed = await refreshSettings();
      if (refreshed) {
        // Only clear dirty state captured at save start; edits made during
        // the flight remain dirty instead of being silently dropped.
        dirtyFieldsRef.current = new Set(
          [...dirtyFieldsRef.current].filter((f) => !dirtyAtStart.has(f)),
        );
        dirtyRef.current = dirtyFieldsRef.current.size > 0;
        // When the backend-normalized result equals the old baseline,
        // refreshSettings skips its set() (unchanged JSON) so the settings
        // effect never resyncs: explicitly resync the just-cleared fields
        // (and their text mirrors) from the store's settings here, or
        // stale display values survive a successful save.
        const freshSettings = useSyncStore.getState().settings;
        if (freshSettings) {
          if (!dirtyFieldsRef.current.has('default_categories')) {
            setCategoriesText(freshSettings.default_categories.join(', '));
          }
          if (!dirtyFieldsRef.current.has('backup_exclude_patterns')) {
            setExcludesText((freshSettings.backup_exclude_patterns ?? DEFAULT_EXCLUDES).join(', '));
          }
          if (!dirtyFieldsRef.current.has('bandwidth_limit_mbps')) {
            setBandwidthText(
              freshSettings.bandwidth_limit_mbps != null ? String(freshSettings.bandwidth_limit_mbps) : '',
            );
          }
          if (!dirtyFieldsRef.current.has('import_threads')) {
            setThreadsText(String(freshSettings.import_threads));
          }
          if (!dirtyFieldsRef.current.has('stale_warning_days')) {
            setStaleDaysText(String(freshSettings.stale_warning_days));
          }
          setDraft((prev) => {
            if (!prev) return prev;
            const merged: AppSettings = { ...prev };
            let changed = false;
            for (const f of dirtyAtStart) {
              if (dirtyFieldsRef.current.has(f)) continue;
              if (JSON.stringify(prev[f]) !== JSON.stringify(freshSettings[f])) {
                (merged as unknown as Record<string, unknown>)[f] = freshSettings[f];
                changed = true;
              }
            }
            return changed ? merged : prev;
          });
        }
        notifySuccess('Settings saved.');
      } else {
        // Reload failed: the store baseline is still pre-save. Keep the
        // dirty set so baseline comparisons stay honest (otherwise a later
        // edit back to the pre-save value reads clean and gets overwritten).
        for (const f of dirtyAtStart) dirtyFieldsRef.current.add(f);
        dirtyRef.current = dirtyFieldsRef.current.size > 0;
        notifyError(
          new Error('Settings were saved, but the app failed to reload them (values may show stale state).'),
          'Saved with refresh failure',
        );
      }
      await refreshProfiles();
      await refreshTools();
    } catch (err) {
      notifyError(err, 'Failed to save settings');
    } finally {
      setSaving(false);
    }
  };

  const handleAutostartToggle = async (next: boolean) => {
    if (autostartBusy) return;
    setAutostartBusy(true);
    try {
      if (next) await enableAutostart();
      else await disableAutostart();
      setAutostart(next);
      notifySuccess(next ? 'TruongSync will start in the tray at login.' : 'Launch at login disabled.');
    } catch (err) {
      notifyError(err, 'Could not update launch at login');
    } finally {
      setAutostartBusy(false);
    }
  };

  const handleOsNativeAutoLaunch = async (next: boolean) => {
    if (osAutoLaunchBusy) return;
    setOsAutoLaunchBusy(true);
    try {
      const msg = await api.setOsNativeAutoLaunch(next);
      setDraft((prev) => (prev ? { ...prev, os_native_auto_launch: next } : prev));
      const refreshed = await refreshSettings();
      if (refreshed) {
        notifySuccess(msg);
      } else {
        notifyError(
          new Error('OS setting changed, but the app failed to reload settings (they may show stale state).'),
          'Saved with refresh failure',
        );
      }
    } catch (err) {
      notifyError(err, 'Could not toggle OS-native auto-launch');
    } finally {
      setOsAutoLaunchBusy(false);
    }
  };

  return (
    <div className="settings-view">
      <ViewHeader
        title="Settings"
        subtitle={`TruongSync v${bootstrap?.version ?? '0.1.0'} · ${bootstrap?.platform ?? 'desktop'} · Data stored in ${bootstrap?.data_dir ?? ''}`}
        actions={
          <button type="button" className="button button-primary" disabled={saving || osAutoLaunchBusy} onClick={() => void handleSave()}>
            <Save size={14} /> {saving ? 'Saving…' : 'Save Changes'}
          </button>
        }
      />

      <fieldset disabled={saving} style={{ border: 0, padding: 0, margin: 0, minWidth: 0 }}>
      {/* Desktop, Tray & Auto-Open */}
      <SectionTitle>Startup &amp; Automatic Detection</SectionTitle>
      <div className="card">
        <div className="card-body">
          <ToggleRow
            label="Start TruongSync in the menu bar / tray at login"
            description="Keeps SD card detection and scheduled backups running quietly in the background."
            checked={autostart}
            disabled={autostartBusy || !autostartKnown}
            onChange={(v) => void handleAutostartToggle(v)}
          />
          {!autostartKnown && isTauri() && (
            <div className="muted" style={{ fontSize: 12, marginBottom: 8 }}>
              Launch-at-login state could not be read.{' '}
              <button type="button" className="button" style={{ padding: '2px 8px' }} onClick={() => void loadAutostart()}>
                Retry
              </button>
            </div>
          )}
          <ToggleRow
            label="Open Import automatically when a camera SD card is inserted"
            description="Detects camera memory cards and ignores regular USB drives."
            checked={draft.auto_open_on_sd_insert}
            onChange={(v) => updateDraft({ auto_open_on_sd_insert: v })}
          />
          <ToggleRow
            label="Notify when a saved backup drive is plugged in"
            description="Pops up a notification whenever one of your registered external SSDs or hard drives connects."
            checked={draft.prompt_on_backup_drive}
            onChange={(v) => updateDraft({ prompt_on_backup_drive: v })}
          />
          <ToggleRow
            label="Open automatically on SD card insert (even when TruongSync is closed)"
            description={
              bootstrap?.platform === 'macos'
                ? 'Uses macOS background monitoring to launch TruongSync automatically whenever you plug in a camera card.'
                : 'Registers TruongSync with Windows AutoPlay for camera memory cards (no admin password needed).'
            }
            checked={draft.os_native_auto_launch}
            disabled={osAutoLaunchBusy}
            onChange={(v) => void handleOsNativeAutoLaunch(v)}
          />
        </div>
      </div>

      {/* Bandwidth & Power */}
      <SectionTitle>Speed, Sleep &amp; Battery</SectionTitle>
      <div className="card">
        <div className="card-body">
          <div className="settings-field">
            <span>Cloud Upload Speed Limit (MB/s — leave blank for Unlimited)</span>
            <input
              type="text"
              inputMode="decimal"
              className="text-input"
              placeholder="Unlimited"
              value={bandwidthText}
              onChange={(e) => {
                setBandwidthText(e.target.value);
                const base = settings?.bandwidth_limit_mbps ?? null;
                const parsed = e.target.value.trim() === '' ? null : Number(e.target.value.trim());
                markFieldDirty('bandwidth_limit_mbps', parsed === base);
              }}
            />
          </div>
          <ToggleRow
            label="Keep computer awake during active transfers"
            description="Prevents sleep while SD card imports, cloud uploads, or external backups are running."
            checked={draft.prevent_sleep_during_transfers}
            onChange={(v) => updateDraft({ prevent_sleep_during_transfers: v })}
          />
          <ToggleRow
            label="Allow automatic scheduled backups while on battery"
            description="When off, automatic backups wait until you plug in power (manual sync always works)."
            checked={draft.sync_on_battery}
            onChange={(v) => updateDraft({ sync_on_battery: v })}
          />
        </div>
      </div>

      {/* Import Defaults */}
      <SectionTitle>Import &amp; Folder Naming Defaults</SectionTitle>
      <div className="card">
        <div className="card-body">
          <div className="settings-field">
            <span>Default Photos Folder</span>
            <div className="row">
              <input
                className="text-input mono"
                value={draft.default_import_root}
                onChange={(e) => updateDraft({ default_import_root: e.target.value })}
              />
              <button
                type="button"
                className="button"
                onClick={async () => {
                  let d: string | null;
                  try {
                    d = await pickDirectory('Choose Default Photos Folder');
                  } catch (err) {
                    notifyError(err, 'Could not open folder picker');
                    return;
                  }
                  if (d) updateDraft({ default_import_root: d });
                }}
              >
                <FolderOpen size={14} /> Browse
              </button>
            </div>
          </div>

          <div className="settings-field">
            <span>Quick Folder Layout Presets</span>
            <div className="row-wrap">
              {FOLDER_TEMPLATE_PRESETS.map((preset) => {
                const selected =
                  draft.folder_template.trim() === preset.template &&
                  draft.date_format.trim() === preset.dateFormat;
                return (
                  <button
                    key={preset.label}
                    type="button"
                    className={`chip-button ${selected ? 'is-selected' : ''}`}
                    onClick={() =>
                      updateDraft({
                        folder_template: preset.template,
                        date_format: preset.dateFormat,
                      })
                    }
                  >
                    {preset.label}
                  </button>
                );
              })}
            </div>
          </div>

          <div className="grid-2">
            <div className="settings-field">
              <span>Folder Naming Pattern</span>
              <input
                className="text-input mono"
                value={draft.folder_template}
                onChange={(e) => updateDraft({ folder_template: e.target.value })}
              />
              <span className="muted" style={{ fontWeight: 400, fontSize: 11 }}>
                Tokens: {'{Year}'}, {'{Month}'}, {'{MonthName}'}, {'{MonthShort}'}, {'{Day}'}, {'{Date}'}, {'{Category}'}, {'{ShootName}'}, {'{Type}'}, {'{Camera}'}
              </span>
            </div>
            <div className="settings-field">
              <span>Date Format (e.g., yyyy-MM-dd or M-dd)</span>
              <input
                className="text-input mono"
                value={draft.date_format}
                onChange={(e) => updateDraft({ date_format: e.target.value })}
              />
            </div>
          </div>

          <div className="grid-3">
            <div className="settings-field">
              <span>RAW Subfolder Name</span>
              <input
                className="text-input mono"
                value={draft.raw_folder_name}
                onChange={(e) => updateDraft({ raw_folder_name: e.target.value })}
              />
            </div>
            <div className="settings-field">
              <span>JPEG Subfolder Name</span>
              <input
                className="text-input mono"
                value={draft.jpeg_folder_name}
                onChange={(e) => updateDraft({ jpeg_folder_name: e.target.value })}
              />
            </div>
            <div className="settings-field">
              <span>Video Subfolder Name</span>
              <input
                className="text-input mono"
                value={draft.video_folder_name}
                onChange={(e) => updateDraft({ video_folder_name: e.target.value })}
              />
            </div>
          </div>

          <div className="settings-field">
            <span>Default Shoot Categories (comma-separated, used when pattern includes {'{Category}'})</span>
            <input
              className="text-input"
              value={categoriesText}
              onChange={(e) => {
                setCategoriesText(e.target.value);
                const parsed = e.target.value.split(',').map((s) => s.trim()).filter(Boolean);
                markFieldDirty(
                  'default_categories',
                  settings ? JSON.stringify(parsed) === JSON.stringify(settings.default_categories) : false,
                );
              }}
            />
          </div>

          <div className="settings-field">
            <span>Backup Exclusions (comma-separated globs or folder names)</span>
            <input
              className="text-input mono"
              value={excludesText}
              placeholder="*.lrcat, *.lrdata, *.cosessiondb"
              onChange={(e) => {
                setExcludesText(e.target.value);
                const parsed = e.target.value.split(',').map((s) => s.trim()).filter(Boolean);
                markFieldDirty(
                  'backup_exclude_patterns',
                  settings
                    ? JSON.stringify(parsed) ===
                        JSON.stringify(settings.backup_exclude_patterns ?? DEFAULT_EXCLUDES)
                    : false,
                );
              }}
            />
            <span className="muted" style={{ fontWeight: 400, fontSize: 11 }}>
              Automatically skipped during Cloud &amp; External Drive backups (protects mutable Lightroom &amp; Capture One catalogs).
            </span>
          </div>

          <div className="grid-2">
            <div className="settings-field">
              <span>Simultaneous File Transfers (1–16)</span>
              <input
                type="number"
                className="text-input"
                min={1}
                max={16}
                value={threadsText}
                onChange={(e) => {
                  setThreadsText(e.target.value);
                  markFieldDirty(
                    'import_threads',
                    settings ? Number(e.target.value.trim()) === settings.import_threads : false,
                  );
                }}
              />
            </div>
            <div className="settings-field">
              <span>Backup Reminder Threshold (Days)</span>
              <input
                type="number"
                className="text-input"
                min={1}
                max={3650}
                value={staleDaysText}
                onChange={(e) => {
                  setStaleDaysText(e.target.value);
                  markFieldDirty(
                    'stale_warning_days',
                    settings ? Number(e.target.value.trim()) === settings.stale_warning_days : false,
                  );
                }}
              />
            </div>
          </div>

          <ToggleRow
            label="Extra-strict byte verification before clearing SD card"
            description="Standard mode verifies file size and waits for disk write confirmation. Turn on to re-read every copied file and verify every byte (slower, maximum safety)."
            checked={draft.deep_verify_move}
            onChange={(v) => updateDraft({ deep_verify_move: v })}
          />
        </div>
      </div>

      {/* Geotagging & Tool Paths */}
      <SectionTitle>GPS Tracks &amp; Advanced Tools</SectionTitle>
      <div className="card">
        <div className="card-body">
          <div className="settings-field">
            <span>Automatic GPS Tracks Folder (matches .gpx files when an SD card is inserted)</span>
            <div className="row">
              <input
                className="text-input mono"
                value={draft.watched_gpx_folder ?? ''}
                placeholder="e.g., ~/Documents/Photography/gpx"
                onChange={(e) =>
                  updateDraft({ watched_gpx_folder: e.target.value || null })
                }
              />
              <button
                type="button"
                className="button"
                onClick={async () => {
                  let d: string | null;
                  try {
                    d = await pickDirectory('Select Automatic GPS Tracks Folder');
                  } catch (err) {
                    notifyError(err, 'Could not open folder picker');
                    return;
                  }
                  if (d) updateDraft({ watched_gpx_folder: d });
                }}
              >
                <FolderOpen size={14} /> Browse
              </button>
            </div>
          </div>

          <ToggleRow
            label="Update file date when adding GPS tags"
            description="Helps photo organizers and DAM apps automatically notice newly added GPS locations."
            checked={draft.bump_mtime_on_backfill}
            onChange={(v) => updateDraft({ bump_mtime_on_backfill: v })}
          />

          <div className="grid-2" style={{ marginTop: 12 }}>
            <div className="settings-field" style={{ marginBottom: 0 }}>
              <span className="row-between">
                <span>Custom ExifTool Path (Advanced)</span>
                <Badge tone={!toolsReady ? 'muted' : toolsError ? 'warn' : tools?.exiftool.available ? 'ok' : 'danger'}>
                  {!toolsReady
                    ? 'Checking…'
                    : toolsError
                      ? 'Check failed'
                      : tools?.exiftool.available
                        ? `${tools.exiftool.bundled ? 'Built-in · ' : ''}v${tools.exiftool.version}`
                        : 'Missing'}
                </Badge>
              </span>
              <input
                className="text-input mono"
                placeholder={tools?.exiftool.path ?? 'Auto-detected'}
                value={draft.exiftool_path_override ?? ''}
                onChange={(e) =>
                  updateDraft({ exiftool_path_override: e.target.value || null })
                }
              />
            </div>

            <div className="settings-field" style={{ marginBottom: 0 }}>
              <span className="row-between">
                <span>Custom rclone Path (Advanced)</span>
                <Badge tone={!toolsReady ? 'muted' : toolsError ? 'warn' : tools?.rclone.available ? 'ok' : 'danger'}>
                  {!toolsReady
                    ? 'Checking…'
                    : toolsError
                      ? 'Check failed'
                      : tools?.rclone.available
                        ? tools.rclone.bundled
                          ? 'Built-in'
                          : 'Found'
                        : 'Missing'}
                </Badge>
              </span>
              <input
                className="text-input mono"
                placeholder={tools?.rclone.path ?? 'Auto-detected'}
                value={draft.rclone_path_override ?? ''}
                onChange={(e) =>
                  updateDraft({ rclone_path_override: e.target.value || null })
                }
              />
            </div>
          </div>
        </div>
      </div>

      {/* Updates & Releases */}
      <SectionTitle>App Updates</SectionTitle>
      <div className="card">
        <div className="card-body">
          <div className="row-between" style={{ flexWrap: 'wrap', gap: 12 }}>
            <div>
              <div style={{ fontWeight: 500, fontSize: 13 }}>
                TruongSync v{bootstrap?.version ?? '0.1.0'}
              </div>
              <div className="muted" style={{ fontSize: 12, marginTop: 2 }}>
                Checks signed releases from GitHub Releases and verifies signatures before installing.
              </div>
            </div>
            <div className="row" style={{ gap: 8 }}>
              <button
                type="button"
                className="button"
                onClick={() =>
                  void openExternalUrl(RELEASES_URL).catch((err) =>
                    notifyError(err, 'Could not open GitHub Releases'),
                  )
                }
              >
                <ExternalLink size={14} /> GitHub Releases
              </button>
              <button
                type="button"
                className="button button-primary"
                disabled={checkingUpdates || installingUpdate}
                onClick={() => void checkForUpdates()}
              >
                <RefreshCw size={14} /> {checkingUpdates ? 'Checking…' : 'Check for Updates'}
              </button>
            </div>
          </div>

          {updateStatus && (
            <div style={{ marginTop: 12, paddingTop: 12, borderTop: '1px solid var(--border)' }}>
              {updateStatus.available && updateStatus.version ? (
                <div className="stack" style={{ gap: 10 }}>
                  <div className="row-between" style={{ flexWrap: 'wrap', gap: 8 }}>
                    <div className="row" style={{ gap: 8 }}>
                      <Badge tone="ok">Update Available</Badge>
                      <strong style={{ fontSize: 13 }}>v{updateStatus.version}</strong>
                    </div>
                    <button
                      type="button"
                      className="button button-primary"
                      disabled={installingUpdate || checkingUpdates}
                      onClick={() => void installUpdate()}
                    >
                      <Download size={14} />{' '}
                      {installingUpdate
                        ? updateProgress?.finished
                          ? 'Installing & Restarting…'
                          : updateProgress?.total
                            ? `Downloading ${Math.min(100, Math.round((updateProgress.downloaded / updateProgress.total) * 100))}%`
                            : `Downloading (${formatBytes(updateProgress?.downloaded ?? 0)})…`
                        : 'Download & Install Update'}
                    </button>
                  </div>
                  {updateStatus.notes && (
                    <pre
                      className="mono muted"
                      style={{
                        fontSize: 12,
                        whiteSpace: 'pre-wrap',
                        margin: 0,
                        padding: 10,
                        borderRadius: 8,
                        background: 'var(--bg-subtle, rgba(255,255,255,0.03))',
                      }}
                    >
                      {updateStatus.notes}
                    </pre>
                  )}
                </div>
              ) : (
                <div className="muted" style={{ fontSize: 12 }}>
                  {updateStatus.notes ?? `You are running the latest version (v${bootstrap?.version ?? '0.1.0'}).`}
                </div>
              )}
            </div>
          )}
        </div>
      </div>
      </fieldset>
    </div>
  );
};
